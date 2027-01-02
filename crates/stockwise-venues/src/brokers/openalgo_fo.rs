//! Read-only F&O (`DerivativeFeed`) adapter for OpenAlgo.
//!
//! Uses only read endpoints documented at <https://docs.openalgo.in>:
//! - `POST /api/v1/expiry`
//! - `POST /api/v1/optionchain`
//! - `POST /api/v1/symbol`
//! - `POST /api/v1/quotes`
//!
//! OpenAlgo does not return per-contract exchange trade timestamps: `quoted_ts_ns` is always
//! `None`, `server_ts_ns` carries `/api/v1/optionchain`'s snapshot-level `server_ts` when present,
//! and `fetched_ts_ns` records when StockWise received the response.

use super::{ID, OpenAlgoVenue, bad, field, list, number, price, shown};
use crate::http::now_ts_ns;
use crate::symbols;
use crate::traits::{DerivativeFeed, VenueError};
use async_trait::async_trait;
use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use stockwise_types::{
    AssetClass, ContractQuote, Currency, DerivativeContract, InstrumentId, OptionChain,
    OptionChainRow, OptionRight, Price, Qty,
};

/// Minimum interval between consecutive F&O read requests on one `OpenAlgoVenue` instance.
/// Matches `broker_quotes.rs` (8 req/s, below OpenAlgo's smallest documented limit of 10 req/s).
const FO_PACE: Duration = Duration::from_millis(125);

/// Resolved Indian F&O underlying mapping for OpenAlgo endpoints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoUnderlying {
    /// Canonical underlying identifier used in returned contracts and chains
    /// (e.g. `NSE_INDEX:NIFTY`, `BSE_INDEX:SENSEX`, `NSE:RELIANCE`, `BSE:RELIANCE`).
    pub underlying: InstrumentId,
    /// OpenAlgo underlying symbol string (e.g. `"NIFTY"`, `"SENSEX"`, `"RELIANCE"`).
    pub symbol: String,
    /// Exchange passed to `/api/v1/optionchain` (`"NSE_INDEX"`, `"BSE_INDEX"`, `"NSE"`, `"BSE"`).
    pub chain_exchange: &'static str,
    /// Derivatives exchange passed to `/api/v1/expiry`, `/api/v1/symbol`, and `/api/v1/quotes`
    /// (`"NFO"` or `"BFO"`).
    pub fo_exchange: &'static str,
}

fn plain_symbol(s: &str, max_len: usize) -> bool {
    !s.is_empty()
        && s.len() <= max_len
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"&-_".contains(&b))
}

fn plain_contract_symbol(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"&-_.".contains(&b))
}

fn index_mapping(sym: &str) -> Option<(&'static str, &'static str, &'static str)> {
    match sym {
        "NIFTY" | "NIFTY50" | "^NSEI" => Some(("NIFTY", "NSE_INDEX", "NFO")),
        "BANKNIFTY" | "^NSEBANK" => Some(("BANKNIFTY", "NSE_INDEX", "NFO")),
        "FINNIFTY" | "^CNXFIN" => Some(("FINNIFTY", "NSE_INDEX", "NFO")),
        "MIDCPNIFTY" | "^CNXMID" => Some(("MIDCPNIFTY", "NSE_INDEX", "NFO")),
        "SENSEX" | "^BSESN" => Some(("SENSEX", "BSE_INDEX", "BFO")),
        "BANKEX" => Some(("BANKEX", "BSE_INDEX", "BFO")),
        _ => None,
    }
}

fn make_mapping(
    symbol: &str,
    chain_exchange: &'static str,
    fo_exchange: &'static str,
) -> Result<FoUnderlying, VenueError> {
    if !plain_symbol(symbol, 32) {
        return Err(VenueError::Rejected {
            venue: ID.to_string(),
            reason: format!("invalid F&O underlying symbol `{symbol}`"),
        });
    }
    let underlying = InstrumentId::try_new(chain_exchange, symbol).map_err(|_| {
        bad(format!(
            "invalid F&O underlying `{chain_exchange}:{symbol}`"
        ))
    })?;
    Ok(FoUnderlying {
        underlying,
        symbol: symbol.to_string(),
        chain_exchange,
        fo_exchange,
    })
}

/// Map an `InstrumentId` to its OpenAlgo underlying symbol, spot/index exchange, and F&O exchange.
///
/// Fails closed on unsupported venues, mismatched exchange prefixes/suffixes, and non-Indian or
/// ambiguous bare symbols.
pub fn resolve_fo_underlying(instrument: &InstrumentId) -> Result<FoUnderlying, VenueError> {
    let refuse = |why: String| {
        Err(VenueError::Rejected {
            venue: ID.to_string(),
            reason: why,
        })
    };
    let venue = instrument.venue();
    let sym = instrument.symbol();

    match venue {
        "NSE_INDEX" => return make_mapping(sym, "NSE_INDEX", "NFO"),
        "BSE_INDEX" => return make_mapping(sym, "BSE_INDEX", "BFO"),
        "NSE" | "NSE_EQ" => {
            if let Some((canonical, chain_ex, fo_ex)) = index_mapping(sym)
                && chain_ex == "NSE_INDEX"
            {
                return make_mapping(canonical, chain_ex, fo_ex);
            }
            if sym.ends_with(".BO") {
                return refuse(format!(
                    "{instrument} mixes NSE prefix with .BO suffix; use .NS or .BO"
                ));
            }
            let ticker = sym.strip_suffix(".NS").unwrap_or(sym);
            return make_mapping(ticker, "NSE", "NFO");
        }
        "BSE" | "BSE_EQ" => {
            if let Some((canonical, chain_ex, fo_ex)) = index_mapping(sym)
                && chain_ex == "BSE_INDEX"
            {
                return make_mapping(canonical, chain_ex, fo_ex);
            }
            if sym.ends_with(".NS") {
                return refuse(format!(
                    "{instrument} mixes BSE prefix with .NS suffix; use .NS or .BO"
                ));
            }
            let ticker = sym.strip_suffix(".BO").unwrap_or(sym);
            return make_mapping(ticker, "BSE", "BFO");
        }
        "AUTO" | "YAHOO" => {
            if let Some((canonical, chain_ex, fo_ex)) = index_mapping(sym) {
                return make_mapping(canonical, chain_ex, fo_ex);
            }
            if let Some(ticker) = sym.strip_suffix(".NS") {
                return make_mapping(ticker, "NSE", "NFO");
            }
            if let Some(ticker) = sym.strip_suffix(".BO") {
                return make_mapping(ticker, "BSE", "BFO");
            }
            if venue == "AUTO" && plain_symbol(sym, 32) {
                if sym == "RELIANCE" {
                    return make_mapping("RELIANCE", "NSE", "NFO");
                }
                if let Some(alias) = symbols::find_alias(sym)
                    && let Some(ticker) = alias.strip_suffix(".NS")
                {
                    return make_mapping(ticker, "NSE", "NFO");
                }
            }
        }
        _ => {}
    }

    refuse(format!(
        "{instrument} is not a supported Indian F&O underlying (use NIFTY, BANKNIFTY, \
         FINNIFTY, MIDCPNIFTY, SENSEX, BANKEX, NSE:SYMBOL, BSE:SYMBOL, SYMBOL.NS, or SYMBOL.BO)"
    ))
}

/// OpenAlgo compact expiry date format used in `/api/v1/optionchain` and contract symbols
/// (e.g. `30DEC25`).
fn compact_expiry(expiry: NaiveDate) -> String {
    expiry.format("%d%b%y").to_string().to_ascii_uppercase()
}

/// Parse OpenAlgo hyphenated expiry date (e.g. `30-DEC-25`).
fn parse_hyphen_expiry(raw: &str) -> Result<NaiveDate, VenueError> {
    let trimmed = raw.trim();
    NaiveDate::parse_from_str(trimmed, "%d-%b-%y")
        .map_err(|_| bad(format!("invalid expiry date `{}`", shown(trimmed))))
}

/// Parse OpenAlgo compact expiry date (e.g. `30DEC25`).
fn parse_compact_expiry(raw: &str) -> Result<NaiveDate, VenueError> {
    let trimmed = raw.trim();
    NaiveDate::parse_from_str(trimmed, "%d%b%y")
        .map_err(|_| bad(format!("invalid compact expiry date `{}`", shown(trimmed))))
}

/// Parse optional Unix seconds timestamp into UTC nanoseconds.
fn optional_ts_ns(value: &Value, name: &str) -> Result<Option<i64>, VenueError> {
    let Some(v) = value.get(name) else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let secs = match v {
        Value::Number(n) => n
            .as_i64()
            .ok_or_else(|| bad(format!("`{name}` must be an integer Unix timestamp")))?,
        Value::String(s) => s
            .trim()
            .parse::<i64>()
            .map_err(|_| bad(format!("`{name}` must be an integer Unix timestamp")))?,
        _ => return Err(bad(format!("`{name}` must be an integer Unix timestamp"))),
    };
    if secs <= 0 {
        return Err(bad(format!("`{name}` must be a positive Unix timestamp")));
    }
    secs.checked_mul(1_000_000_000)
        .map(Some)
        .ok_or_else(|| bad(format!("`{name}` overflows nanosecond timestamp")))
}

/// Required strictly positive decimal field (used for `strike`, `lotsize`, `tick_size`).
fn required_positive(row: &Value, name: &str) -> Result<Decimal, VenueError> {
    let d = number(row, name)?;
    if d <= Decimal::ZERO {
        return Err(bad(format!("`{name}` must be greater than zero")));
    }
    Ok(d)
}

/// Optional non-negative decimal field (used for `volume`, `oi`, `bid_qty`, `ask_qty`).
fn optional_non_negative(row: &Value, name: &str) -> Result<Option<Decimal>, VenueError> {
    if row.get(name).is_none_or(Value::is_null) {
        return Ok(None);
    }
    let d = number(row, name)?;
    if d < Decimal::ZERO {
        return Err(bad(format!("`{name}` is below zero")));
    }
    Ok(Some(d))
}

fn optional_label(row: &Value) -> Option<String> {
    let raw = row.get("label")?.as_str()?;
    let clean = shown(raw.trim());
    (!clean.is_empty()).then_some(clean)
}

fn parse_option_leg(
    row: &Value,
    underlying: &FoUnderlying,
    expiry: NaiveDate,
    strike: Price,
    right: OptionRight,
    server_ts_ns: Option<i64>,
    fetched_ts_ns: i64,
) -> Result<ContractQuote, VenueError> {
    let symbol = field(row, "symbol")?;
    if !plain_contract_symbol(symbol) {
        return Err(bad("an option leg has an odd symbol"));
    }
    let id = InstrumentId::try_new(underlying.fo_exchange, symbol)
        .map_err(|_| bad("an option leg has an invalid symbol"))?;
    let lot_size = Qty::new(required_positive(row, "lotsize")?);
    let tick_size = Price::try_new(required_positive(row, "tick_size")?)
        .map_err(|_| bad("`tick_size` must be greater than zero"))?;
    let contract = DerivativeContract {
        id,
        underlying: underlying.underlying.clone(),
        asset_class: AssetClass::OptionContract {
            expiry,
            strike,
            right,
        },
        quote_currency: Currency::INR,
        lot_size,
        tick_size,
        label: optional_label(row),
    };
    let quote = ContractQuote {
        contract,
        ltp: price(row, "ltp")?,
        bid: price(row, "bid")?,
        ask: price(row, "ask")?,
        bid_qty: optional_non_negative(row, "bid_qty")?.map(Qty::new),
        ask_qty: optional_non_negative(row, "ask_qty")?.map(Qty::new),
        open: price(row, "open")?,
        high: price(row, "high")?,
        low: price(row, "low")?,
        prev_close: price(row, "prev_close")?,
        volume: optional_non_negative(row, "volume")?,
        open_interest: optional_non_negative(row, "oi")?,
        // OpenAlgo optionchain never returns per-leg exchange trade timestamps.
        quoted_ts_ns: None,
        server_ts_ns,
        fetched_ts_ns,
    };
    quote
        .validate()
        .map_err(|e| bad(format!("invalid option leg quote: {e}")))?;
    Ok(quote)
}

impl OpenAlgoVenue {
    async fn paced_read(&self, path: &str, body: Value) -> Result<Value, VenueError> {
        let wait = {
            let mut next = self.fo_next_at.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            let turn = next.map_or(now, |t| t.max(now));
            *next = Some(turn + FO_PACE);
            turn.saturating_duration_since(now)
        };
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
        self.read(path, body).await
    }
}

#[async_trait]
impl DerivativeFeed for OpenAlgoVenue {
    fn id(&self) -> &str {
        ID
    }

    async fn fetch_expiries(
        &self,
        underlying: &InstrumentId,
        futures: bool,
    ) -> Result<Vec<NaiveDate>, VenueError> {
        let fo = resolve_fo_underlying(underlying)?;
        let instrument_type = if futures { "futures" } else { "options" };
        let body = json!({
            "symbol": fo.symbol,
            "exchange": fo.fo_exchange,
            "instrumenttype": instrument_type,
        });
        let answer = self.paced_read("expiry", body).await?;
        let raw_dates = list(&answer, "/data")?;
        let mut dates = Vec::with_capacity(raw_dates.len());
        for entry in raw_dates {
            let raw = entry
                .as_str()
                .ok_or_else(|| bad("an expiry entry is not a string"))?;
            dates.push(parse_hyphen_expiry(raw)?);
        }
        dates.sort();
        dates.dedup();
        Ok(dates)
    }

    async fn fetch_option_chain(
        &self,
        underlying: &InstrumentId,
        expiry: NaiveDate,
        strike_count: Option<u32>,
    ) -> Result<OptionChain, VenueError> {
        if strike_count == Some(0) {
            return Err(VenueError::Rejected {
                venue: ID.to_string(),
                reason: "strike_count must be greater than zero".to_string(),
            });
        }
        let fo = resolve_fo_underlying(underlying)?;
        let expiry_compact = compact_expiry(expiry);
        let mut body = json!({
            "underlying": fo.symbol,
            "exchange": fo.chain_exchange,
            "expiry_date": expiry_compact,
        });
        if let Some(count) = strike_count {
            body["strike_count"] = json!(count);
        }
        let answer = self.paced_read("optionchain", body).await?;
        let fetched_ts_ns = now_ts_ns();

        if let Some(resp_expiry) = answer.get("expiry_date").and_then(Value::as_str) {
            let parsed = parse_compact_expiry(resp_expiry)?;
            if parsed != expiry {
                return Err(bad(format!(
                    "option chain returned expiry {parsed}, expected {expiry}"
                )));
            }
        }
        if let Some(resp_ex) = answer.get("underlying_exchange").and_then(Value::as_str)
            && !resp_ex.eq_ignore_ascii_case(fo.chain_exchange)
        {
            return Err(bad(format!(
                "option chain returned exchange `{}`, expected `{}`",
                shown(resp_ex),
                fo.chain_exchange
            )));
        }

        let expiry_ts_ns = optional_ts_ns(&answer, "expiry_ts")?;
        let server_ts_ns = optional_ts_ns(&answer, "server_ts")?;
        let raw_rows = list(&answer, "/chain")?;
        let mut rows = Vec::with_capacity(raw_rows.len());
        for entry in raw_rows {
            let strike = Price::try_new(required_positive(entry, "strike")?)
                .map_err(|_| bad("`strike` must be greater than zero"))?;
            let call = match entry.get("ce") {
                None | Some(Value::Null) => None,
                Some(leg) => Some(parse_option_leg(
                    leg,
                    &fo,
                    expiry,
                    strike,
                    OptionRight::Call,
                    server_ts_ns,
                    fetched_ts_ns,
                )?),
            };
            let put = match entry.get("pe") {
                None | Some(Value::Null) => None,
                Some(leg) => Some(parse_option_leg(
                    leg,
                    &fo,
                    expiry,
                    strike,
                    OptionRight::Put,
                    server_ts_ns,
                    fetched_ts_ns,
                )?),
            };
            rows.push(OptionChainRow { strike, call, put });
        }
        rows.sort_by_key(|row| row.strike);

        let chain = OptionChain {
            underlying: fo.underlying,
            expiry,
            underlying_ltp: price(&answer, "underlying_ltp")?,
            underlying_prev_close: price(&answer, "underlying_prev_close")?,
            atm_strike: price(&answer, "atm_strike")?,
            expiry_ts_ns,
            server_ts_ns,
            fetched_ts_ns,
            source: ID.to_string(),
            rows,
        };
        chain
            .validate()
            .map_err(|e| bad(format!("invalid option chain: {e}")))?;
        Ok(chain)
    }

    async fn fetch_future_quote(
        &self,
        underlying: &InstrumentId,
        expiry: NaiveDate,
    ) -> Result<ContractQuote, VenueError> {
        let fo = resolve_fo_underlying(underlying)?;
        let contract_symbol = format!("{}{}FUT", fo.symbol, compact_expiry(expiry));
        let contract_id = InstrumentId::try_new(fo.fo_exchange, &contract_symbol)
            .map_err(|_| bad(format!("invalid futures contract `{contract_symbol}`")))?;

        let meta_answer = self
            .paced_read(
                "symbol",
                json!({
                    "symbol": contract_symbol,
                    "exchange": fo.fo_exchange,
                }),
            )
            .await?;
        let meta = meta_answer.get("data").unwrap_or(&Value::Null);
        let instrument_type = field(meta, "instrumenttype")?;
        if instrument_type != "FUT" {
            return Err(bad(format!(
                "expected instrumenttype `FUT` for {contract_id}, got `{}`",
                shown(instrument_type)
            )));
        }
        if let Some(resp_ex) = meta.get("exchange").and_then(Value::as_str)
            && resp_ex != fo.fo_exchange
        {
            return Err(bad(format!(
                "expected exchange `{}`, got `{}`",
                fo.fo_exchange,
                shown(resp_ex)
            )));
        }
        if let Some(resp_sym) = meta.get("symbol").and_then(Value::as_str)
            && resp_sym != contract_symbol
        {
            return Err(bad(format!(
                "expected symbol `{contract_symbol}`, got `{}`",
                shown(resp_sym)
            )));
        }
        if let Some(resp_expiry) = meta.get("expiry").and_then(Value::as_str)
            && !resp_expiry.trim().is_empty()
        {
            let parsed = parse_hyphen_expiry(resp_expiry)?;
            if parsed != expiry {
                return Err(bad(format!(
                    "symbol returned expiry {parsed}, expected {expiry}"
                )));
            }
        }
        let lot_size = Qty::new(required_positive(meta, "lotsize")?);
        let tick_size = Price::try_new(required_positive(meta, "tick_size")?)
            .map_err(|_| bad("`tick_size` must be greater than zero"))?;

        let quote_answer = self
            .paced_read(
                "quotes",
                json!({
                    "symbol": contract_symbol,
                    "exchange": fo.fo_exchange,
                }),
            )
            .await?;
        let fetched_ts_ns = now_ts_ns();
        let data = quote_answer.get("data").unwrap_or(&Value::Null);

        let contract = DerivativeContract {
            id: contract_id,
            underlying: fo.underlying,
            asset_class: AssetClass::Future { expiry },
            quote_currency: Currency::INR,
            lot_size,
            tick_size,
            label: None,
        };
        let quote = ContractQuote {
            contract,
            ltp: price(data, "ltp")?,
            bid: price(data, "bid")?,
            ask: price(data, "ask")?,
            bid_qty: None,
            ask_qty: None,
            open: price(data, "open")?,
            high: price(data, "high")?,
            low: price(data, "low")?,
            prev_close: price(data, "prev_close")?,
            volume: optional_non_negative(data, "volume")?,
            open_interest: optional_non_negative(data, "oi")?,
            // OpenAlgo /api/v1/quotes returns no timestamp at all.
            quoted_ts_ns: None,
            server_ts_ns: None,
            fetched_ts_ns,
        };
        quote
            .validate()
            .map_err(|e| bad(format!("invalid futures quote: {e}")))?;
        Ok(quote)
    }
}
