//! Adapter for a user's own OpenAlgo server, written from its public API documentation
//! (<https://docs.openalgo.in>). Nothing the server says is taken on trust.

use crate::http::{
    DEFAULT_TIMEOUT_SECS, http_client_builder, map_reqwest_error, now_ts_ns, parse_decimal_value,
};
use crate::instruments::exchange_and_ticker;
use crate::secrets::Secret;
use crate::traits::{ExecutionVenue, VenueError};
use async_trait::async_trait;
use reqwest::{Client, StatusCode, Url};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt;
use stockwise_types::{
    Currency, ExecutionEvent, InstrumentId, Lot, Money, OrderIntent, OrderType, Position, Price,
    Qty, SessionState, Side, Tick, TimeInForce,
};
use tokio::sync::Mutex;

const ID: &str = "openalgo";
/// OpenAlgo files the orders it gets under this name.
const STRATEGY: &str = "StockWise";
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

/// The body of `POST /api/v1/placeorder`, without the API key.
fn order_body(intent: &OrderIntent) -> Result<Value, VenueError> {
    let rejected = |reason: String| VenueError::Rejected {
        venue: ID.to_string(),
        reason,
    };
    intent.validate().map_err(|e| rejected(e.to_string()))?;
    let OrderIntent::Submit {
        instrument,
        side,
        qty,
        order_type,
        tif,
        ..
    } = intent
    else {
        return Err(VenueError::Unsupported(
            "openalgo can only place new orders".to_string(),
        ));
    };
    // OpenAlgo's order has no field for how long it stands.
    if *tif != TimeInForce::Day {
        return Err(VenueError::Unsupported(format!(
            "openalgo time-in-force '{tif:?}' is not supported (expected Day)"
        )));
    }
    let (exchange, ticker) = exchange_and_ticker(ID, instrument)?;
    let (price_type, price, trigger) = match order_type {
        OrderType::Market => ("MARKET", None, None),
        OrderType::Limit { price } => ("LIMIT", Some(price), None),
        OrderType::Stop { trigger } => ("SL-M", None, Some(trigger)),
        OrderType::StopLimit { trigger, limit } => ("SL", Some(limit), Some(trigger)),
    };
    let mut body = json!({
        "strategy": STRATEGY,
        "symbol": ticker,
        "action": match side { Side::Buy => "BUY", Side::Sell => "SELL" },
        "exchange": exchange.as_str(),
        "pricetype": price_type,
        "product": "CNC",
        "quantity": super::checked_integer_qty(ID, qty)?.to_string(),
    });
    if let Some(price) = price {
        body["price"] = json!(price.as_decimal().to_string());
    }
    if let Some(trigger) = trigger {
        body["trigger_price"] = json!(trigger.as_decimal().to_string());
    }
    Ok(body)
}

/// What happened to a request that changes something at the broker.
enum Written {
    Done(Value),
    Refused(String),
    /// Queued in OpenAlgo's Action Center until its owner approves it.
    Queued,
    NotSent(VenueError),
    Unclear(String),
}

/// What this program has sent since it started.
#[derive(Default)]
struct Sent {
    /// Our order id to the broker's.
    orders: BTreeMap<String, String>,
    /// An order that may be at the broker, or may reach it later.
    unsettled: Option<String>,
}

/// A user's own OpenAlgo server.
pub struct OpenAlgoVenue {
    url: String,
    api_key: Secret,
    client: Client,
    sent: Mutex<Sent>,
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
            sent: Mutex::default(),
        })
    }

    /// Text from the server, made safe to show: no API key, no control codes, not too long.
    fn shown(&self, text: &str) -> String {
        text.replace(self.api_key.expose(), "[key]")
            .chars()
            .filter(|c| !c.is_control())
            .take(200)
            .collect()
    }

    /// The HTTP status and the JSON of the answer, `Null` if it is not JSON.
    async fn post(
        &self,
        path: &str,
        mut body: Value,
    ) -> Result<(StatusCode, Value), reqwest::Error> {
        body["apikey"] = json!(self.api_key.expose());
        let response = self
            .client
            .post(format!("{}/api/v1/{path}", self.url))
            .json(&body)
            .send()
            .await?;
        let status = response.status();
        let text = response.text().await?;
        Ok((status, serde_json::from_str(&text).unwrap_or(Value::Null)))
    }

    fn why(&self, status: StatusCode, answer: &Value) -> String {
        match answer.get("message").and_then(Value::as_str) {
            Some(message) => format!("HTTP {}: {}", status.as_u16(), self.shown(message)),
            None => format!("HTTP {}", status.as_u16()),
        }
    }

    /// Ask for something that changes nothing.
    async fn read(&self, path: &str, body: Value) -> Result<Value, VenueError> {
        let (status, answer) = self
            .post(path, body)
            .await
            .map_err(|e| map_reqwest_error(ID, e))?;
        if status == StatusCode::TOO_MANY_REQUESTS {
            return Err(VenueError::RateLimited {
                venue: ID.to_string(),
                retry_after_ms: None,
            });
        }
        match answer.get("status").and_then(Value::as_str) {
            Some("success") if status.is_success() => Ok(answer),
            Some("error") => Err(VenueError::Rejected {
                venue: ID.to_string(),
                reason: self.why(status, &answer),
            }),
            _ => Err(VenueError::Http(format!(
                "{ID}: {path} gave no usable answer (HTTP {})",
                status.as_u16()
            ))),
        }
    }

    /// Send an order or a cancel, once.
    async fn write(&self, path: &str, body: Value) -> Written {
        let (status, answer) = match self.post(path, body).await {
            Ok(reply) => reply,
            Err(e) if e.is_connect() => return Written::NotSent(map_reqwest_error(ID, e)),
            Err(e) => return Written::Unclear(map_reqwest_error(ID, e).to_string()),
        };
        // These are refusals made before anything reaches the broker.
        if matches!(status.as_u16(), 400 | 401 | 403 | 404 | 422) {
            return Written::Refused(self.why(status, &answer));
        }
        if !status.is_success() {
            return Written::Unclear(self.why(status, &answer));
        }
        let mode = answer
            .get("mode")
            .map(|mode| mode.as_str().unwrap_or("unknown"));
        match (answer.get("status").and_then(Value::as_str), mode) {
            (Some("success"), None) => Written::Done(answer),
            (Some("success"), Some("semi_auto")) => Written::Queued,
            (Some("success"), Some("analyze")) => Written::Refused(
                "OpenAlgo is in analyzer mode: this was simulated and nothing reached the broker"
                    .to_string(),
            ),
            (Some("error"), _) => Written::Refused(self.why(status, &answer)),
            _ => Written::Unclear("an answer that could not be read".to_string()),
        }
    }

    /// The broker that the server is signed in to.
    pub async fn broker(&self) -> Result<String, VenueError> {
        let answer = self.read("ping", json!({})).await?;
        let data = answer.get("data").unwrap_or(&Value::Null);
        Ok(self.shown(field(data, "broker")?))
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
}

#[async_trait]
impl ExecutionVenue for OpenAlgoVenue {
    fn id(&self) -> &str {
        ID
    }

    /// After an order whose fate is not known, no other order is sent by this venue.
    async fn submit(&self, intent: &OrderIntent) -> Result<ExecutionEvent, VenueError> {
        let body = order_body(intent)?;
        let id = intent.client_order_id().to_string();
        let mut sent = self.sent.lock().await;
        if let Some(earlier) = &sent.unsettled {
            return Err(VenueError::Rejected {
                venue: ID.to_string(),
                reason: format!(
                    "not sent: order {earlier} may be at the broker or waiting for approval. \
                     Check the order book in OpenAlgo, then start StockWise again"
                ),
            });
        }
        if sent.orders.contains_key(&id) {
            return Err(VenueError::Rejected {
                venue: ID.to_string(),
                reason: format!("not sent: order {id} was already placed"),
            });
        }
        // Set before sending, so that a request dropped half way still counts.
        sent.unsettled = Some(id.clone());
        let unclear = |why: String| {
            VenueError::Http(format!(
                "{ID}: order {id} may or may not have been placed ({why}). Check the order book \
                 in OpenAlgo before you send anything again"
            ))
        };
        match self.write("placeorder", body).await {
            Written::Done(answer) => {
                let order_id = answer
                    .get("orderid")
                    .and_then(Value::as_str)
                    .filter(|order_id| valid_order_id(order_id))
                    .ok_or_else(|| unclear("success without a usable order id".to_string()))?;
                sent.unsettled = None;
                sent.orders.insert(id.clone(), order_id.to_string());
                Ok(ExecutionEvent::Accepted {
                    client_order_id: id,
                    venue_order_id: order_id.to_string(),
                })
            }
            Written::Refused(reason) => {
                sent.unsettled = None;
                Ok(ExecutionEvent::Rejected {
                    client_order_id: id,
                    reason,
                })
            }
            Written::NotSent(e) => {
                sent.unsettled = None;
                Err(e)
            }
            Written::Queued => Err(VenueError::Http(format!(
                "{ID}: order {id} is waiting for approval in OpenAlgo's Action Center and is not \
                 at the broker yet. Approve or reject it there; do not send it again"
            ))),
            Written::Unclear(why) => Err(unclear(why)),
        }
    }

    /// Only an order placed by this program since it started can be cancelled here.
    async fn cancel(&self, client_order_id: &str) -> Result<ExecutionEvent, VenueError> {
        let rejected = |reason: String| VenueError::Rejected {
            venue: ID.to_string(),
            reason,
        };
        let order_id = self
            .sent
            .lock()
            .await
            .orders
            .get(client_order_id)
            .cloned()
            .ok_or_else(|| {
                rejected(format!(
                    "no OpenAlgo order id is known for {client_order_id}; cancel it in OpenAlgo"
                ))
            })?;
        let unclear = |why: String| {
            VenueError::Http(format!(
                "{ID}: order {order_id} may or may not be cancelled ({why}). Check the order \
                 book in OpenAlgo"
            ))
        };
        let body = json!({ "orderid": order_id, "strategy": STRATEGY });
        match self.write("cancelorder", body).await {
            Written::Done(answer)
                if answer.get("orderid").and_then(Value::as_str) == Some(&order_id) =>
            {
                Ok(ExecutionEvent::Cancelled {
                    client_order_id: client_order_id.to_string(),
                })
            }
            Written::Done(_) => Err(unclear("the answer names another order".to_string())),
            Written::Refused(reason) => Err(rejected(reason)),
            Written::NotSent(e) => Err(e),
            Written::Queued => Err(unclear("it was queued for approval".to_string())),
            Written::Unclear(why) => Err(unclear(why)),
        }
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
