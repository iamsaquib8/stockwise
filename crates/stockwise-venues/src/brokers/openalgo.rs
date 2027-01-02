//! Adapter for a user's own OpenAlgo server, written from its public API documentation
//! (<https://docs.openalgo.in>). It only reads, and nothing the server says is taken on trust.

use crate::http::{
    DEFAULT_TIMEOUT_SECS, http_client_builder, map_reqwest_error, now_ts_ns, parse_decimal_value,
};
use crate::instruments::exchange_and_ticker;
use crate::secrets::Secret;
use crate::sources;
use crate::traits::{ExecutionVenue, VenueError};
use async_trait::async_trait;
use reqwest::{Client, StatusCode, Url};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt;
use stockwise_types::{
    BookLevel, Currency, ExecutionEvent, InstrumentId, Lot, Money, OrderBookL2, OrderIntent,
    Position, Price, Qty, SessionState, Side, Tick,
};

/// Its name for machines.
pub const ID: &str = "openalgo";
/// Its name for a reader.
pub const NAME: &str = "OpenAlgo";
const EXCHANGES: &[&str] = &[
    "NSE",
    "BSE",
    "NFO",
    "BFO",
    "CDS",
    "BCD",
    "MCX",
    "NCDEX",
    "NCO",
    "NSE_INDEX",
    "BSE_INDEX",
    "MCX_INDEX",
    "GLOBAL_INDEX",
    "CRYPTO",
];

/// Stored in the keyring under `venue:openalgo`.
#[derive(Debug, Clone, Deserialize)]
pub struct OpenAlgoCredentials {
    /// The API key of the user's OpenAlgo server.
    pub api_key: Secret,
    /// The only server the key is sent to, saved from the settings file at login.
    pub url: String,
}

/// `raw` without a trailing slash, if the API key may be sent to it: `https://`, or `http://` to
/// this computer.
pub fn server_url(raw: &str) -> Result<String, VenueError> {
    let refuse = |why: &str| {
        Err(VenueError::Rejected {
            venue: ID.to_string(),
            reason: format!("the OpenAlgo address {why}"),
        })
    };
    let Ok(url) = Url::parse(raw.trim()) else {
        return refuse("is not a web address such as http://127.0.0.1:5000");
    };
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return refuse("must not have a user name, a password, `?` or `#`");
    }
    let this_computer = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    match url.scheme() {
        "https" => {}
        "http" if this_computer => {}
        "http" => {
            return refuse(
                "is plain http://, so the API key would travel unprotected; use https://, or an \
                 address on this computer",
            );
        }
        _ => return refuse("must start with https:// or http://"),
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

/// A delivery holding. OpenAlgo does not say what it cost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAlgoHolding {
    /// The share, such as `NSE:SBIN`.
    pub instrument: InstrumentId,
    /// `CNC`, `MIS` or `NRML`.
    pub product: String,
    /// Shares held.
    pub qty: Decimal,
}

/// A row of the position book. A closed position has a quantity of zero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAlgoPosition {
    /// The instrument, such as `NSE:SBIN`.
    pub instrument: InstrumentId,
    /// `CNC`, `MIS` or `NRML`.
    pub product: String,
    /// Net quantity, negative when short.
    pub qty: Decimal,
    /// `None` when the server has no entry price, or says its average is something else.
    pub entry_price: Option<Price>,
}

/// Where an order in the order book stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenAlgoOrderStatus {
    /// Working at the exchange.
    Open,
    /// A stop order waiting for its trigger.
    TriggerPending,
    /// Fully executed.
    Complete,
    /// Refused.
    Rejected,
    /// Cancelled.
    Cancelled,
    /// A state the documentation does not list.
    Unknown,
}

/// An order of the current day.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAlgoOrder {
    /// The broker's order id.
    pub order_id: String,
    /// The instrument ordered.
    pub instrument: InstrumentId,
    /// Buy or sell.
    pub side: Side,
    /// Quantity ordered.
    pub qty: Decimal,
    /// Limit price, `None` for a market order.
    pub price: Option<Price>,
    /// Trigger price of a stop order.
    pub trigger_price: Option<Price>,
    /// Where it stands.
    pub status: OpenAlgoOrderStatus,
}

fn bad(why: impl fmt::Display) -> VenueError {
    VenueError::Parse(format!("{ID}: {why}"))
}

fn field<'a>(row: &'a Value, name: &str) -> Result<&'a str, VenueError> {
    row.get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| bad(format!("an answer has no `{name}`")))
}

fn list<'a>(value: &'a Value, pointer: &str) -> Result<&'a [Value], VenueError> {
    value
        .pointer(pointer)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| bad(format!("an answer has no list at `{pointer}`")))
}

fn number(row: &Value, name: &str) -> Result<Decimal, VenueError> {
    row.get(name)
        .and_then(|v| parse_decimal_value(v, name).ok())
        .ok_or_else(|| bad(format!("`{name}` is missing or not a number")))
}

/// Zero, or no field at all, means that there is no price.
fn price(row: &Value, name: &str) -> Result<Option<Price>, VenueError> {
    if row.get(name).is_none_or(Value::is_null) {
        return Ok(None);
    }
    let value = number(row, name)?;
    if value.is_zero() {
        return Ok(None);
    }
    Price::try_new(value)
        .map(Some)
        .map_err(|_| bad(format!("`{name}` is below zero")))
}

fn instrument(row: &Value) -> Result<InstrumentId, VenueError> {
    let exchange = field(row, "exchange")?;
    let symbol = field(row, "symbol")?;
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"&-_.".contains(&b);
    if !EXCHANGES.contains(&exchange) || symbol.len() > 64 || !symbol.bytes().all(plain) {
        return Err(bad("an answer names an unknown exchange or an odd symbol"));
    }
    InstrumentId::try_new(exchange, symbol).map_err(|_| bad("an answer has an empty symbol"))
}

/// Only crypto trades in parts of a unit.
fn quantity(row: &Value, instrument: &InstrumentId) -> Result<Decimal, VenueError> {
    let qty = number(row, "quantity")?;
    if instrument.venue() != "CRYPTO" && !qty.is_integer() {
        return Err(bad(format!(
            "{instrument} has a quantity that is not whole"
        )));
    }
    Ok(qty)
}

fn depth_levels(
    raw: &[Value],
    instrument: &InstrumentId,
    side: &str,
) -> Result<Vec<BookLevel>, VenueError> {
    let mut out = Vec::with_capacity(raw.len());
    for row in raw {
        let px = number(row, "price")?;
        let qty = number(row, "quantity")?;
        // Outside market hours, Indian brokers commonly pad depth arrays with zeroed slots.
        if px.is_zero() && qty.is_zero() {
            continue;
        }
        let price = Price::try_new(px)
            .map_err(|_| bad(format!("depth `{side}.price` must be greater than zero")))?;
        if qty < Decimal::ZERO {
            return Err(bad(format!("depth `{side}.quantity` is below zero")));
        }
        if !qty.is_integer() {
            return Err(bad(format!(
                "{instrument} depth `{side}.quantity` is not whole"
            )));
        }
        if qty.is_zero() {
            continue;
        }
        out.push(BookLevel {
            price,
            qty: Qty::new(qty),
        });
    }
    Ok(out)
}

fn product(row: &Value) -> Result<String, VenueError> {
    match field(row, "product")? {
        known @ ("CNC" | "MIS" | "NRML") => Ok(known.to_string()),
        _ => Err(bad("an answer names an unknown product")),
    }
}

fn holding(row: &Value) -> Result<OpenAlgoHolding, VenueError> {
    let instrument = instrument(row)?;
    let qty = quantity(row, &instrument)?;
    if qty < Decimal::ZERO {
        return Err(bad(format!("{instrument} is held in a negative quantity")));
    }
    Ok(OpenAlgoHolding {
        product: product(row)?,
        instrument,
        qty,
    })
}

fn position(row: &Value) -> Result<OpenAlgoPosition, VenueError> {
    let instrument = instrument(row)?;
    let qty = quantity(row, &instrument)?;
    // With `average_price_basis` the average is a settlement price, not what was paid.
    let entry_price = match row.get("average_price_basis") {
        Some(_) => None,
        None => price(row, "average_price")?,
    };
    Ok(OpenAlgoPosition {
        product: product(row)?,
        instrument,
        qty,
        entry_price,
    })
}

fn valid_order_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

fn order(row: &Value) -> Result<OpenAlgoOrder, VenueError> {
    let order_id = field(row, "orderid")?;
    if !valid_order_id(order_id) {
        return Err(bad("an order has an odd id"));
    }
    let instrument = instrument(row)?;
    let qty = quantity(row, &instrument)?;
    if qty <= Decimal::ZERO {
        return Err(bad("an order has no quantity"));
    }
    let side = match field(row, "action")? {
        "BUY" => Side::Buy,
        "SELL" => Side::Sell,
        _ => return Err(bad("an order is neither BUY nor SELL")),
    };
    let status = match field(row, "order_status")? {
        "open" => OpenAlgoOrderStatus::Open,
        "trigger pending" => OpenAlgoOrderStatus::TriggerPending,
        "complete" => OpenAlgoOrderStatus::Complete,
        "rejected" => OpenAlgoOrderStatus::Rejected,
        "cancelled" => OpenAlgoOrderStatus::Cancelled,
        _ => OpenAlgoOrderStatus::Unknown,
    };
    Ok(OpenAlgoOrder {
        order_id: order_id.to_string(),
        price: price(row, "price")?,
        trigger_price: price(row, "trigger_price")?,
        instrument,
        side,
        qty,
        status,
    })
}

/// Text from the server with the API key taken out. Control codes go first, so that none of them
/// can keep the key in two pieces.
fn redact(value: &mut Value, key: &str) {
    match value {
        Value::String(text) => {
            let visible: String = text.chars().filter(|c| !c.is_control()).collect();
            if visible.contains(key) {
                *text = visible.replace(key, "[key]");
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| redact(item, key)),
        Value::Object(fields) => fields.values_mut().for_each(|field| redact(field, key)),
        _ => {}
    }
}

/// Text from the server, fit to print: no control codes, not too long.
fn shown(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(200).collect()
}

/// Whether `error` is the server's answer to a key it does not take. It says the same when the login at the
/// broker has expired.
fn is_login(error: &VenueError) -> bool {
    matches!(error, VenueError::Rejected { reason, .. }
        if reason.starts_with("HTTP 401") || reason.starts_with("HTTP 403"))
}

/// Whether `error` is about the server and not about the share that was asked for.
pub(crate) fn is_down(error: &VenueError) -> bool {
    is_login(error)
        || matches!(
            error,
            VenueError::Timeout(_) | VenueError::Disconnected(_) | VenueError::RateLimited { .. }
        )
}

/// Why the server gave nothing, for a reader, and what to do about it.
#[must_use]
pub fn plain(error: &VenueError) -> String {
    match error {
        VenueError::Rejected { reason, .. } if is_login(error) => format!(
            "{NAME} does not accept the login ({reason}). It says this too when the login at your broker has \
             expired: sign in to the broker in {NAME} again. If the key has changed, run `stockwise venue \
             login {ID}`"
        ),
        VenueError::Rejected { reason, .. } => format!("{NAME} refused the request ({reason})"),
        other => sources::plain(NAME, other),
    }
}

fn read_only() -> VenueError {
    VenueError::Unsupported("openalgo is read only: StockWise sends it no orders".to_string())
}

/// A user's own OpenAlgo server.
pub struct OpenAlgoVenue {
    url: String,
    api_key: Secret,
    client: Client,
}

impl fmt::Debug for OpenAlgoVenue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAlgoVenue")
            .field("url", &self.url)
            .field("api_key", &self.api_key)
            .finish_non_exhaustive()
    }
}

impl OpenAlgoVenue {
    /// Refuses a missing key and an address that would show it to others.
    pub fn new(creds: OpenAlgoCredentials) -> Result<Self, VenueError> {
        if !creds.api_key.is_real() {
            return Err(VenueError::AuthMissing(ID.to_string()));
        }
        let url = server_url(&creds.url)?;
        let mut client = http_client_builder(DEFAULT_TIMEOUT_SECS);
        // A proxy from the environment would be sent a request to this computer unencrypted.
        if url.starts_with("http://") {
            client = client.no_proxy();
        }
        Ok(Self {
            client: client
                .build()
                .map_err(|e| VenueError::Http(format!("failed to build HTTP client: {e}")))?,
            url,
            api_key: creds.api_key,
        })
    }

    /// Every endpoint used here only reads. The key is taken out of the answer before anything
    /// else looks at it.
    async fn read(&self, path: &str, mut body: Value) -> Result<Value, VenueError> {
        body["apikey"] = json!(self.api_key.expose());
        let failed = |e| map_reqwest_error(ID, e);
        let response = self
            .client
            .post(format!("{}/api/v1/{path}", self.url))
            .json(&body)
            .send()
            .await
            .map_err(failed)?;
        let status = response.status();
        if status == StatusCode::TOO_MANY_REQUESTS {
            let header_secs = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok());
            let body_secs = match header_secs {
                Some(_) => None,
                None => response
                    .text()
                    .await
                    .ok()
                    .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                    .and_then(|v| v.get("retry_after").and_then(Value::as_u64)),
            };
            return Err(VenueError::RateLimited {
                venue: ID.to_string(),
                retry_after_ms: header_secs
                    .or(body_secs)
                    .map(|secs| secs.saturating_mul(1_000)),
            });
        }
        let text = response.text().await.map_err(failed)?;
        let mut answer = serde_json::from_str(&text).unwrap_or(Value::Null);
        redact(&mut answer, self.api_key.expose());
        match answer.get("status").and_then(Value::as_str) {
            Some("success") if status.is_success() => Ok(answer),
            Some("error") => {
                let message = answer.get("message").and_then(Value::as_str);
                Err(VenueError::Rejected {
                    venue: ID.to_string(),
                    reason: format!(
                        "HTTP {}: {}",
                        status.as_u16(),
                        shown(message.unwrap_or("no reason given"))
                    ),
                })
            }
            _ => Err(VenueError::Http(format!(
                "{ID}: {path} gave no usable answer (HTTP {})",
                status.as_u16()
            ))),
        }
    }

    /// The broker that the server is signed in to.
    pub async fn broker(&self) -> Result<String, VenueError> {
        let answer = self.read("ping", json!({})).await?;
        let data = answer.get("data").unwrap_or(&Value::Null);
        Ok(shown(field(data, "broker")?))
    }

    /// Whether the server simulates orders instead of sending them to the broker.
    pub async fn analyzer_mode(&self) -> Result<bool, VenueError> {
        self.read("analyzer", json!({}))
            .await?
            .pointer("/data/analyze_mode")
            .and_then(Value::as_bool)
            .ok_or_else(|| bad("an answer has no `analyze_mode`"))
    }

    /// Delivery holdings.
    pub async fn holdings(&self) -> Result<Vec<OpenAlgoHolding>, VenueError> {
        let answer = self.read("holdings", json!({})).await?;
        list(&answer, "/data/holdings")?
            .iter()
            .map(holding)
            .collect()
    }

    /// The position book, closed positions included.
    pub async fn position_book(&self) -> Result<Vec<OpenAlgoPosition>, VenueError> {
        let answer = self.read("positionbook", json!({})).await?;
        list(&answer, "/data")?.iter().map(position).collect()
    }

    /// The orders of the day.
    pub async fn order_book(&self) -> Result<Vec<OpenAlgoOrder>, VenueError> {
        let answer = self.read("orderbook", json!({})).await?;
        list(&answer, "/data/orders")?.iter().map(order).collect()
    }

    /// The latest quote of an NSE or BSE share, and the previous close if the broker gives one.
    pub async fn quote(
        &self,
        instrument: &InstrumentId,
    ) -> Result<(Tick, Option<Price>), VenueError> {
        let (exchange, ticker) = exchange_and_ticker(ID, instrument)?;
        let body = json!({ "symbol": ticker, "exchange": exchange.as_str() });
        let answer = self.read("quotes", body).await?;
        let data = answer.get("data").unwrap_or(&Value::Null);
        let tick = Tick {
            instrument: instrument.clone(),
            ts_ns: now_ts_ns(),
            last: price(data, "ltp")?.ok_or_else(|| bad("a quote has no last price"))?,
            size: Qty::new(Decimal::ZERO),
            bid: price(data, "bid")?,
            ask: price(data, "ask")?,
            session: SessionState::Regular,
        };
        Ok((tick, price(data, "prev_close")?))
    }

    /// Level-2 order book snapshot (up to 5 levels from OpenAlgo) for an NSE or BSE share.
    ///
    /// OpenAlgo `/api/v1/depth` does not include an exchange snapshot timestamp, so `ts_ns`
    /// records the local UTC fetch time. Never caches or falls back to old levels.
    pub async fn depth(
        &self,
        instrument: &InstrumentId,
        depth: usize,
    ) -> Result<OrderBookL2, VenueError> {
        let (exchange, ticker) = exchange_and_ticker(ID, instrument)?;
        let body = json!({ "symbol": ticker, "exchange": exchange.as_str() });
        let answer = self.read("depth", body).await?;
        let data = answer
            .get("data")
            .filter(|v| v.is_object())
            .ok_or_else(|| bad("depth answer has no `data` object"))?;
        let mut bids = depth_levels(list(data, "/bids")?, instrument, "bid")?;
        let mut asks = depth_levels(list(data, "/asks")?, instrument, "ask")?;
        bids.sort_by_key(|a| std::cmp::Reverse(a.price));
        asks.sort_by_key(|a| a.price);
        if depth > 0 {
            bids.truncate(depth);
            asks.truncate(depth);
        }
        let book = OrderBookL2 {
            instrument: instrument.clone(),
            ts_ns: now_ts_ns(),
            bids,
            asks,
        };
        book.validate_not_crossed()
            .map_err(|e| bad(format!("depth invariant: {e}")))?;
        Ok(book)
    }
}

#[async_trait]
impl ExecutionVenue for OpenAlgoVenue {
    fn id(&self) -> &str {
        ID
    }

    /// Refused before any request: the connector only reads.
    async fn submit(&self, _: &OrderIntent) -> Result<ExecutionEvent, VenueError> {
        Err(read_only())
    }

    async fn cancel(&self, _: &str) -> Result<ExecutionEvent, VenueError> {
        Err(read_only())
    }

    /// Open NSE and BSE positions, one for each share. Fails instead of leaving one out or
    /// making up what it cost.
    async fn positions(&self) -> Result<Vec<Position>, VenueError> {
        let ts_ns = now_ts_ns();
        let mut out: BTreeMap<InstrumentId, Position> = BTreeMap::new();
        for row in self.position_book().await? {
            if row.qty.is_zero() {
                continue;
            }
            let instrument = row.instrument;
            if !matches!(instrument.venue(), "NSE" | "BSE") {
                return Err(VenueError::Unsupported(format!(
                    "{ID} has a position in {instrument}; only NSE and BSE shares are supported"
                )));
            }
            let unit_cost = row
                .entry_price
                .ok_or_else(|| bad(format!("no entry price for {instrument}")))?;
            let held = out
                .entry(instrument.clone())
                .or_insert_with(|| Position::new(instrument.clone(), Currency::INR, Decimal::ONE));
            if held
                .lots
                .first()
                .is_some_and(|lot| lot.qty.is_long() != (row.qty > Decimal::ZERO))
            {
                return Err(VenueError::Unsupported(format!(
                    "{ID} has {instrument} both long and short"
                )));
            }
            held.lots.push(Lot {
                qty: Qty::new(row.qty),
                unit_cost,
                fee: Decimal::ZERO,
                opened_ts_ns: ts_ns,
            });
        }
        Ok(out.into_values().collect())
    }

    /// Available cash, which OpenAlgo gives for Indian brokers in rupees.
    async fn balances(&self) -> Result<Vec<Money>, VenueError> {
        let answer = self.read("funds", json!({})).await?;
        let data = answer.get("data").unwrap_or(&Value::Null);
        Ok(vec![Money::new(
            number(data, "availablecash")?,
            Currency::INR,
        )])
    }
}
