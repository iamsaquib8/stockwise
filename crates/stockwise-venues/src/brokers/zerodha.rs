//! Zerodha Kite Connect v3 execution connector.

use crate::http::{
    DEFAULT_TIMEOUT_SECS, build_http_client, map_reqwest_error, now_ts_ns, parse_decimal_value,
    parse_price_value, read_checked_body, sha256_hex,
};
use crate::secrets::Secret;
use crate::traits::{BrokerHolding, BrokerPortfolio, ExecutionVenue, VenueError};
use async_trait::async_trait;
use reqwest::Client;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use stockwise_types::{
    Currency, ExecutionEvent, InstrumentId, Lot, Money, OrderIntent, OrderType, Position, Qty,
    Side, TimeInForce,
};

const VENUE_ID: &str = "zerodha";

/// Default Kite Connect v3 REST API base URL.
pub const DEFAULT_BASE_URL: &str = "https://api.kite.trade";

/// Kite Connect session exchange checksum: lowercase hex `sha256(api_key + request_token + api_secret)`.
#[must_use]
pub fn kite_checksum(api_key: &str, request_token: &str, api_secret: &str) -> String {
    sha256_hex(&format!("{api_key}{request_token}{api_secret}"))
}

/// Zerodha Kite Connect credentials stored in the keyring under `venue:zerodha`.
#[derive(Clone, Deserialize)]
pub struct ZerodhaCredentials {
    /// Kite app API key.
    pub api_key: Secret,
    /// Kite daily access token.
    pub access_token: Secret,
    /// Optional API secret (used for session token exchange checksum).
    #[serde(default)]
    pub api_secret: Secret,
}

impl ZerodhaCredentials {
    /// Validate that `api_key` and `access_token` are non-empty and not placeholders.
    pub fn validate(&self) -> Result<(), VenueError> {
        if !self.api_key.is_real() || !self.access_token.is_real() {
            return Err(VenueError::AuthMissing("zerodha".to_string()));
        }
        Ok(())
    }
}

impl fmt::Debug for ZerodhaCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ZerodhaCredentials")
            .field("api_key", &self.api_key)
            .field("access_token", &self.access_token)
            .field("api_secret", &self.api_secret)
            .finish()
    }
}

/// Build form key/value pairs for `POST /orders/regular`.
pub fn build_submit_form(intent: &OrderIntent) -> Result<Vec<(String, String)>, VenueError> {
    intent.validate().map_err(|e| VenueError::Rejected {
        venue: "zerodha".into(),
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
            "zerodha submit expects OrderIntent::Submit".to_string(),
        ));
    };

    let exchange = match instrument.venue() {
        "NSE" => "NSE",
        "BSE" => "BSE",
        other => {
            return Err(VenueError::Unsupported(format!(
                "zerodha exchange '{other}' is not supported (expected NSE or BSE)"
            )));
        }
    };
    let tx_type = match side {
        Side::Buy => "BUY",
        Side::Sell => "SELL",
    };
    let validity = match tif {
        TimeInForce::Day => "DAY",
        TimeInForce::Ioc => "IOC",
        other => {
            return Err(VenueError::Unsupported(format!(
                "zerodha time-in-force '{other:?}' is not supported (expected Day or Ioc)"
            )));
        }
    };
    let qty_int = super::checked_integer_qty("zerodha", qty)?;
    let mut fields = vec![
        ("exchange".to_string(), exchange.to_string()),
        ("tradingsymbol".to_string(), instrument.symbol().to_string()),
        ("transaction_type".to_string(), tx_type.to_string()),
        ("quantity".to_string(), qty_int.to_string()),
        ("product".to_string(), "CNC".to_string()),
        ("validity".to_string(), validity.to_string()),
        ("tag".to_string(), truncate_tag(client_order_id)),
    ];

    match order_type {
        OrderType::Market => {
            fields.push(("order_type".to_string(), "MARKET".to_string()));
        }
        OrderType::Limit { price } => {
            fields.push(("order_type".to_string(), "LIMIT".to_string()));
            fields.push(("price".to_string(), price.as_decimal().to_string()));
        }
        OrderType::Stop { trigger } => {
            fields.push(("order_type".to_string(), "SL-M".to_string()));
            fields.push((
                "trigger_price".to_string(),
                trigger.as_decimal().to_string(),
            ));
        }
        OrderType::StopLimit { trigger, limit } => {
            fields.push(("order_type".to_string(), "SL".to_string()));
            fields.push((
                "trigger_price".to_string(),
                trigger.as_decimal().to_string(),
            ));
            fields.push(("price".to_string(), limit.as_decimal().to_string()));
        }
    }
    Ok(fields)
}

fn truncate_tag(id: &str) -> String {
    id.chars().take(20).collect()
}

/// Parse a Zerodha order placement JSON response (`{"status":"success","data":{"order_id":"..."}}`).
pub fn parse_order_response(
    body: &str,
    client_order_id: &str,
) -> Result<ExecutionEvent, VenueError> {
    let val: Value =
        serde_json::from_str(body).map_err(|e| VenueError::Parse(format!("zerodha order: {e}")))?;
    if val.get("status").and_then(Value::as_str) == Some("error") {
        let reason = val
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("kite order rejected")
            .to_string();
        return Ok(ExecutionEvent::Rejected {
            client_order_id: client_order_id.to_string(),
            reason,
        });
    }
    let venue_order_id = val
        .pointer("/data/order_id")
        .and_then(Value::as_str)
        .ok_or_else(|| VenueError::Parse("zerodha order missing data.order_id".to_string()))?
        .to_string();
    Ok(ExecutionEvent::Accepted {
        client_order_id: client_order_id.to_string(),
        venue_order_id,
    })
}

/// Parse a Zerodha cancel order JSON response (`{"status":"success",...}`).
pub fn parse_cancel_response(
    body: &str,
    client_order_id: &str,
) -> Result<ExecutionEvent, VenueError> {
    let val: Value = serde_json::from_str(body)
        .map_err(|e| VenueError::Parse(format!("zerodha cancel: {e}")))?;
    match val.get("status").and_then(Value::as_str) {
        Some("success") => Ok(ExecutionEvent::Cancelled {
            client_order_id: client_order_id.to_string(),
        }),
        Some("error") => {
            let reason = val
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("kite cancel rejected")
                .to_string();
            Err(VenueError::Rejected {
                venue: "zerodha".to_string(),
                reason,
            })
        }
        _ => Err(VenueError::Parse(
            "zerodha cancel missing or unexpected status".to_string(),
        )),
    }
}

/// Parse Zerodha `GET /portfolio/positions` JSON response using the `data.net` array.
pub fn parse_positions_response(body: &str) -> Result<Vec<Position>, VenueError> {
    let val: Value = serde_json::from_str(body)
        .map_err(|e| VenueError::Parse(format!("zerodha positions: {e}")))?;
    let rows = val
        .pointer("/data/net")
        .and_then(Value::as_array)
        .ok_or_else(|| VenueError::Parse("zerodha positions missing data.net".to_string()))?;
    let ts_ns = now_ts_ns();
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let qty = parse_decimal_value(
            row.get("quantity").ok_or_else(|| {
                VenueError::Parse("zerodha position missing quantity".to_string())
            })?,
            "quantity",
        )?;
        if qty.is_zero() {
            continue;
        }
        let exch = row.get("exchange").and_then(Value::as_str).unwrap_or("NSE");
        let sym = row
            .get("tradingsymbol")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                VenueError::Parse("zerodha position missing tradingsymbol".to_string())
            })?;
        let instrument = InstrumentId::try_new(exch, sym)
            .map_err(|e| VenueError::Parse(format!("zerodha position symbol: {e}")))?;
        let mut pos = Position::new(instrument, Currency::INR, Decimal::ONE);
        if let Some(avg_val) = row.get("average_price") {
            let d = parse_decimal_value(avg_val, "average_price")?;
            if d > Decimal::ZERO {
                let unit_cost = parse_price_value(avg_val, "average_price")?;
                pos.lots.push(Lot {
                    qty: Qty::new(qty),
                    unit_cost,
                    fee: Decimal::ZERO,
                    opened_ts_ns: ts_ns,
                });
            }
        }
        out.push(pos);
    }
    Ok(out)
}

/// Parse Zerodha `GET /user/margins` JSON response into INR equity cash balance.
pub fn parse_margins_response(body: &str) -> Result<Vec<Money>, VenueError> {
    let val: Value = serde_json::from_str(body)
        .map_err(|e| VenueError::Parse(format!("zerodha margins: {e}")))?;
    let cash_val = val
        .pointer("/data/equity/available/live_balance")
        .or_else(|| val.pointer("/data/equity/available/cash"))
        .ok_or_else(|| {
            VenueError::Parse("zerodha margins missing equity available cash".to_string())
        })?;
    let amount = parse_decimal_value(cash_val, "live_balance")?;
    Ok(vec![Money::new(amount, Currency::INR)])
}

/// Zerodha Kite Connect v3 execution venue.
pub struct ZerodhaVenue {
    base_url: String,
    creds: ZerodhaCredentials,
    client: Client,
}

impl fmt::Debug for ZerodhaVenue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ZerodhaVenue")
            .field("base_url", &self.base_url)
            .field("creds", &self.creds)
            .finish()
    }
}

impl ZerodhaVenue {
    /// Construct a Zerodha venue targeting [`DEFAULT_BASE_URL`].
    pub fn new(creds: ZerodhaCredentials) -> Result<Self, VenueError> {
        Self::with_base_url(creds, DEFAULT_BASE_URL)
    }

    /// Construct a Zerodha venue targeting a custom base URL.
    pub fn with_base_url(
        creds: ZerodhaCredentials,
        base_url: impl Into<String>,
    ) -> Result<Self, VenueError> {
        creds.validate()?;
        let client = build_http_client(DEFAULT_TIMEOUT_SECS)?;
        Ok(Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            creds,
            client,
        })
    }

    fn auth_headers(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let token = format!(
            "token {}:{}",
            self.creds.api_key.expose(),
            self.creds.access_token.expose()
        );
        req.header("X-Kite-Version", "3")
            .header("Authorization", token)
    }
}

#[async_trait]
impl ExecutionVenue for ZerodhaVenue {
    fn id(&self) -> &str {
        "zerodha"
    }

    async fn submit(&self, intent: &OrderIntent) -> Result<ExecutionEvent, VenueError> {
        let form = build_submit_form(intent)?;
        let resp = self
            .auth_headers(
                self.client
                    .post(format!("{}/orders/regular", self.base_url)),
            )
            .form(&form)
            .send()
            .await
            .map_err(|e| map_reqwest_error(VENUE_ID, e))?;
        let body = read_checked_body(VENUE_ID, resp).await?;
        parse_order_response(&body, intent.client_order_id())
    }

    async fn cancel(&self, client_order_id: &str) -> Result<ExecutionEvent, VenueError> {
        let resp = self
            .auth_headers(self.client.delete(format!(
                "{}/orders/regular/{client_order_id}",
                self.base_url
            )))
            .send()
            .await
            .map_err(|e| map_reqwest_error(VENUE_ID, e))?;
        let body = read_checked_body(VENUE_ID, resp).await?;
        parse_cancel_response(&body, client_order_id)
    }

    async fn positions(&self) -> Result<Vec<Position>, VenueError> {
        let resp = self
            .auth_headers(
                self.client
                    .get(format!("{}/portfolio/positions", self.base_url)),
            )
            .send()
            .await
            .map_err(|e| map_reqwest_error(VENUE_ID, e))?;
        let body = read_checked_body(VENUE_ID, resp).await?;
        parse_positions_response(&body)
    }

    /// Fetch available account cash balances reported by the venue.
    async fn balances(&self) -> Result<Vec<Money>, VenueError> {
        let resp = self
            .auth_headers(self.client.get(format!("{}/user/margins", self.base_url)))
            .send()
            .await
            .map_err(|e| map_reqwest_error(VENUE_ID, e))?;
        let body = read_checked_body(VENUE_ID, resp).await?;
        parse_margins_response(&body)
    }
}

/// Mutual fund holding returned by `GET /mf/holdings`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KiteMfHolding {
    pub folio: String,
    pub fund: String,
    pub tradingsymbol: String,
    pub average_price: Decimal,
    pub last_price: Decimal,
    pub quantity: Decimal,
    pub pnl: Decimal,
    pub pledged_quantity: Decimal,
}

/// Mutual fund SIP returned by `GET /mf/sips`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KiteMfSip {
    pub sip_id: String,
    pub tradingsymbol: String,
    pub fund: String,
    pub status: String,
    pub instalment_amount: Decimal,
    pub frequency: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instalment_day: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_instalment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_instalments: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_instalments: Option<i64>,
}

/// GTT trigger returned by `GET /gtt/triggers`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KiteGttTrigger {
    pub id: i64,
    pub trigger_type: String,
    pub status: String,
    pub tradingsymbol: String,
    pub exchange: String,
    pub trigger_values: Vec<Decimal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_price: Option<Decimal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

/// Trade execution row returned by `GET /trades`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KiteTrade {
    pub trade_id: String,
    pub order_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exchange_order_id: Option<String>,
    pub tradingsymbol: String,
    pub exchange: String,
    pub transaction_type: String,
    pub product: String,
    pub average_price: Decimal,
    pub quantity: Decimal,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill_timestamp: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exchange_timestamp: Option<String>,
}

/// Request item for `POST /charges/orders` (virtual contract note calculation).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderChargeRequest {
    pub order_id: String,
    pub exchange: String,
    pub tradingsymbol: String,
    pub transaction_type: String,
    pub variety: String,
    pub product: String,
    pub order_type: String,
    pub quantity: Decimal,
    pub average_price: Decimal,
}

/// GST breakdown returned inside [`OrderChargeBreakdown`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KiteGst {
    pub igst: Decimal,
    pub cgst: Decimal,
    pub sgst: Decimal,
    pub total: Decimal,
}

/// Itemised charges returned by `POST /charges/orders`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderChargeBreakdown {
    pub transaction_tax: Decimal,
    pub transaction_tax_type: String,
    pub exchange_turnover_charge: Decimal,
    pub sebi_turnover_charge: Decimal,
    pub brokerage: Decimal,
    pub stamp_duty: Decimal,
    pub gst: KiteGst,
    pub total: Decimal,
}

/// Session credentials returned by `POST /session/token`.
///
/// Custom `Debug` never leaks secrets.
#[derive(Clone)]
pub struct ZerodhaSession {
    pub api_key: Secret,
    pub access_token: Secret,
    pub api_secret: Secret,
    pub user_id: Option<String>,
    pub user_name: Option<String>,
    pub login_time: Option<String>,
}

impl ZerodhaSession {
    /// Serialize the keyring credential JSON blob (`api_key`, `access_token`, `api_secret`).
    #[must_use]
    pub fn to_credential_json(&self) -> String {
        serde_json::json!({
            "api_key": self.api_key.expose(),
            "access_token": self.access_token.expose(),
            "api_secret": self.api_secret.expose(),
        })
        .to_string()
    }
}

impl fmt::Debug for ZerodhaSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ZerodhaSession")
            .field("api_key", &self.api_key)
            .field("access_token", &self.access_token)
            .field("api_secret", &self.api_secret)
            .field("user_id", &self.user_id)
            .field("user_name", &self.user_name)
            .field("login_time", &self.login_time)
            .finish()
    }
}

fn kite_data_array<'a>(val: &'a Value, ctx: &str) -> Result<&'a Vec<Value>, VenueError> {
    if val.get("status").and_then(Value::as_str) == Some("error") {
        let reason = val
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("kite request rejected")
            .to_string();
        return Err(VenueError::Rejected {
            venue: "zerodha".to_string(),
            reason,
        });
    }
    val.get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| VenueError::Parse(format!("zerodha {ctx} missing data array")))
}

fn opt_decimal(row: &Value, field: &str) -> Result<Decimal, VenueError> {
    match row.get(field) {
        None | Some(Value::Null) => Ok(Decimal::ZERO),
        Some(v) => parse_decimal_value(v, field),
    }
}

fn opt_positive_decimal(row: &Value, field: &str) -> Result<Option<Decimal>, VenueError> {
    match row.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let d = parse_decimal_value(v, field)?;
            Ok((d > Decimal::ZERO).then_some(d))
        }
    }
}

fn req_str(row: &Value, field: &str, ctx: &str) -> Result<String, VenueError> {
    row.get(field)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| VenueError::Parse(format!("zerodha {ctx} missing {field}")))
}

fn opt_str(row: &Value, field: &str) -> Option<String> {
    row.get(field).and_then(Value::as_str).map(str::to_string)
}

/// Parse Zerodha `GET /portfolio/holdings` JSON response into [`BrokerHolding`] rows.
pub fn parse_holdings_response(body: &str) -> Result<Vec<BrokerHolding>, VenueError> {
    let val: Value = serde_json::from_str(body)
        .map_err(|e| VenueError::Parse(format!("zerodha holdings: {e}")))?;
    let rows = kite_data_array(&val, "holdings")?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let qty = opt_decimal(row, "quantity")?;
        let t1_qty = opt_decimal(row, "t1_quantity")?;
        let collateral_qty = opt_decimal(row, "collateral_quantity")?;
        if (qty + t1_qty + collateral_qty).is_zero() {
            continue;
        }
        let symbol = req_str(row, "tradingsymbol", "holding")?;
        let exchange = opt_str(row, "exchange").unwrap_or_else(|| "NSE".to_string());
        let isin = opt_str(row, "isin").filter(|s| !s.is_empty());
        let avg_price = opt_positive_decimal(row, "average_price")?;
        let last_price = opt_positive_decimal(row, "last_price")?;
        out.push(BrokerHolding {
            symbol,
            exchange,
            isin,
            qty,
            t1_qty,
            collateral_qty,
            avg_price,
            last_price,
        });
    }
    Ok(out)
}

/// Parse Zerodha `GET /mf/holdings` JSON response.
pub fn parse_mf_holdings_response(body: &str) -> Result<Vec<KiteMfHolding>, VenueError> {
    let val: Value = serde_json::from_str(body)
        .map_err(|e| VenueError::Parse(format!("zerodha mf holdings: {e}")))?;
    let rows = kite_data_array(&val, "mf holdings")?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(KiteMfHolding {
            folio: opt_str(row, "folio").unwrap_or_default(),
            fund: req_str(row, "fund", "mf holding")?,
            tradingsymbol: req_str(row, "tradingsymbol", "mf holding")?,
            average_price: opt_decimal(row, "average_price")?,
            last_price: opt_decimal(row, "last_price")?,
            quantity: opt_decimal(row, "quantity")?,
            pnl: opt_decimal(row, "pnl")?,
            pledged_quantity: opt_decimal(row, "pledged_quantity")?,
        });
    }
    Ok(out)
}

/// Parse Zerodha `GET /mf/sips` JSON response.
pub fn parse_mf_sips_response(body: &str) -> Result<Vec<KiteMfSip>, VenueError> {
    let val: Value = serde_json::from_str(body)
        .map_err(|e| VenueError::Parse(format!("zerodha mf sips: {e}")))?;
    let rows = kite_data_array(&val, "mf sips")?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(KiteMfSip {
            sip_id: req_str(row, "sip_id", "mf sip")?,
            tradingsymbol: req_str(row, "tradingsymbol", "mf sip")?,
            fund: opt_str(row, "fund").unwrap_or_default(),
            status: opt_str(row, "status").unwrap_or_default(),
            instalment_amount: opt_decimal(row, "instalment_amount")?,
            frequency: opt_str(row, "frequency").unwrap_or_default(),
            instalment_day: row.get("instalment_day").and_then(Value::as_i64),
            next_instalment: opt_str(row, "next_instalment"),
            completed_instalments: row.get("completed_instalments").and_then(Value::as_i64),
            pending_instalments: row.get("pending_instalments").and_then(Value::as_i64),
        });
    }
    Ok(out)
}

/// Parse Zerodha `GET /gtt/triggers` JSON response.
pub fn parse_gtt_triggers_response(body: &str) -> Result<Vec<KiteGttTrigger>, VenueError> {
    let val: Value = serde_json::from_str(body)
        .map_err(|e| VenueError::Parse(format!("zerodha gtt triggers: {e}")))?;
    let rows = kite_data_array(&val, "gtt triggers")?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let id = row
            .get("id")
            .and_then(Value::as_i64)
            .ok_or_else(|| VenueError::Parse("zerodha gtt trigger missing id".to_string()))?;
        let cond = row.get("condition").unwrap_or(&Value::Null);
        let tradingsymbol = req_str(cond, "tradingsymbol", "gtt condition")?;
        let exchange = opt_str(cond, "exchange").unwrap_or_else(|| "NSE".to_string());
        let trigger_values = match cond.get("trigger_values").and_then(Value::as_array) {
            Some(arr) => arr
                .iter()
                .map(|v| parse_decimal_value(v, "trigger_values"))
                .collect::<Result<Vec<_>, _>>()?,
            None => Vec::new(),
        };
        let last_price = opt_positive_decimal(cond, "last_price")?;
        out.push(KiteGttTrigger {
            id,
            trigger_type: opt_str(row, "type").unwrap_or_default(),
            status: opt_str(row, "status").unwrap_or_default(),
            tradingsymbol,
            exchange,
            trigger_values,
            last_price,
            created_at: opt_str(row, "created_at"),
            updated_at: opt_str(row, "updated_at"),
            expires_at: opt_str(row, "expires_at"),
        });
    }
    Ok(out)
}

/// Parse Zerodha `GET /trades` JSON response.
pub fn parse_trades_response(body: &str) -> Result<Vec<KiteTrade>, VenueError> {
    let val: Value = serde_json::from_str(body)
        .map_err(|e| VenueError::Parse(format!("zerodha trades: {e}")))?;
    let rows = kite_data_array(&val, "trades")?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(KiteTrade {
            trade_id: req_str(row, "trade_id", "trade")?,
            order_id: req_str(row, "order_id", "trade")?,
            exchange_order_id: opt_str(row, "exchange_order_id"),
            tradingsymbol: req_str(row, "tradingsymbol", "trade")?,
            exchange: opt_str(row, "exchange").unwrap_or_else(|| "NSE".to_string()),
            transaction_type: opt_str(row, "transaction_type").unwrap_or_default(),
            product: opt_str(row, "product").unwrap_or_default(),
            average_price: opt_decimal(row, "average_price")?,
            quantity: opt_decimal(row, "quantity")?,
            fill_timestamp: opt_str(row, "fill_timestamp"),
            exchange_timestamp: opt_str(row, "exchange_timestamp"),
        });
    }
    Ok(out)
}

/// Parse Zerodha `POST /charges/orders` JSON response into exact-`Decimal` breakdowns.
pub fn parse_order_charges_response(body: &str) -> Result<Vec<OrderChargeBreakdown>, VenueError> {
    let val: Value = serde_json::from_str(body)
        .map_err(|e| VenueError::Parse(format!("zerodha order charges: {e}")))?;
    let rows = kite_data_array(&val, "order charges")?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let charges = row
            .get("charges")
            .ok_or_else(|| VenueError::Parse("zerodha order charge missing charges".to_string()))?;
        let gst_val = charges.get("gst").unwrap_or(&Value::Null);
        let gst = KiteGst {
            igst: opt_decimal(gst_val, "igst")?,
            cgst: opt_decimal(gst_val, "cgst")?,
            sgst: opt_decimal(gst_val, "sgst")?,
            total: opt_decimal(gst_val, "total")?,
        };
        out.push(OrderChargeBreakdown {
            transaction_tax: opt_decimal(charges, "transaction_tax")?,
            transaction_tax_type: opt_str(charges, "transaction_tax_type").unwrap_or_default(),
            exchange_turnover_charge: opt_decimal(charges, "exchange_turnover_charge")?,
            sebi_turnover_charge: opt_decimal(charges, "sebi_turnover_charge")?,
            brokerage: opt_decimal(charges, "brokerage")?,
            stamp_duty: opt_decimal(charges, "stamp_duty")?,
            gst,
            total: opt_decimal(charges, "total")?,
        });
    }
    Ok(out)
}

/// Parse Zerodha `POST /session/token` JSON response without echoing secret values in errors.
pub fn parse_session_token_response(
    body: &str,
    api_key: &str,
    api_secret: &str,
) -> Result<ZerodhaSession, VenueError> {
    let val: Value = serde_json::from_str(body).map_err(|_| {
        VenueError::Parse("zerodha session token response is not valid JSON".into())
    })?;
    if val.get("status").and_then(Value::as_str) == Some("error") {
        let reason = val
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("kite session token exchange rejected")
            .to_string();
        return Err(VenueError::Rejected {
            venue: "zerodha".to_string(),
            reason,
        });
    }
    let data = val
        .get("data")
        .ok_or_else(|| VenueError::Parse("zerodha session token response missing data".into()))?;
    let access_token = data
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            VenueError::Parse("zerodha session token response missing access_token".into())
        })?;
    Ok(ZerodhaSession {
        api_key: Secret::new(api_key),
        access_token: Secret::new(access_token),
        api_secret: Secret::new(api_secret),
        user_id: opt_str(data, "user_id"),
        user_name: opt_str(data, "user_name"),
        login_time: opt_str(data, "login_time"),
    })
}

/// Exchange a Kite Connect daily `request_token` for an `access_token` at [`DEFAULT_BASE_URL`].
///
/// Secrets are never included in error messages or logs.
pub async fn exchange_request_token(
    api_key: &str,
    request_token: &str,
    api_secret: &str,
) -> Result<ZerodhaSession, VenueError> {
    exchange_request_token_at(DEFAULT_BASE_URL, api_key, request_token, api_secret).await
}

/// Exchange a Kite Connect daily `request_token` for an `access_token` at a custom `base_url`.
///
/// Secrets are never included in error messages or logs.
pub async fn exchange_request_token_at(
    base_url: &str,
    api_key: &str,
    request_token: &str,
    api_secret: &str,
) -> Result<ZerodhaSession, VenueError> {
    let api_key = api_key.trim();
    let request_token = request_token.trim();
    let api_secret = api_secret.trim();
    if !crate::secrets::is_real(api_key)
        || !crate::secrets::is_real(request_token)
        || !crate::secrets::is_real(api_secret)
    {
        return Err(VenueError::AuthMissing(
            "zerodha session exchange requires api_key, request_token, and api_secret".to_string(),
        ));
    }
    let checksum = kite_checksum(api_key, request_token, api_secret);
    let client = build_http_client(DEFAULT_TIMEOUT_SECS)?;
    let url = format!("{}/session/token", base_url.trim_end_matches('/'));
    let resp = client
        .post(url)
        .header("X-Kite-Version", "3")
        .form(&[
            ("api_key", api_key),
            ("request_token", request_token),
            ("checksum", checksum.as_str()),
        ])
        .send()
        .await
        .map_err(|e| map_reqwest_error("zerodha", e))?;
    let body = read_checked_body("zerodha", resp).await?;
    parse_session_token_response(&body, api_key, api_secret)
}

impl ZerodhaVenue {
    async fn get_json(&self, path: &str) -> Result<String, VenueError> {
        let resp = self
            .auth_headers(self.client.get(format!("{}{path}", self.base_url)))
            .send()
            .await
            .map_err(|e| map_reqwest_error(VENUE_ID, e))?;
        read_checked_body(VENUE_ID, resp).await
    }

    /// Fetch delivery holdings via `GET /portfolio/holdings` (free on Personal tier).
    pub async fn holdings(&self) -> Result<Vec<BrokerHolding>, VenueError> {
        let body = self.get_json("/portfolio/holdings").await?;
        parse_holdings_response(&body)
    }

    /// Fetch mutual fund holdings via `GET /mf/holdings` (free on Personal tier).
    pub async fn mf_holdings(&self) -> Result<Vec<KiteMfHolding>, VenueError> {
        let body = self.get_json("/mf/holdings").await?;
        parse_mf_holdings_response(&body)
    }

    /// Fetch mutual fund SIPs via `GET /mf/sips` (free on Personal tier).
    pub async fn mf_sips(&self) -> Result<Vec<KiteMfSip>, VenueError> {
        let body = self.get_json("/mf/sips").await?;
        parse_mf_sips_response(&body)
    }

    /// Fetch GTT triggers via `GET /gtt/triggers` (free on Personal tier).
    pub async fn gtt_triggers(&self) -> Result<Vec<KiteGttTrigger>, VenueError> {
        let body = self.get_json("/gtt/triggers").await?;
        parse_gtt_triggers_response(&body)
    }

    /// Fetch trades for the day via `GET /trades` (free on Personal tier).
    pub async fn trades(&self) -> Result<Vec<KiteTrade>, VenueError> {
        let body = self.get_json("/trades").await?;
        parse_trades_response(&body)
    }

    /// Fetch virtual contract note charges via `POST /charges/orders` (free on Personal tier).
    pub async fn order_charges(
        &self,
        orders: &[OrderChargeRequest],
    ) -> Result<Vec<OrderChargeBreakdown>, VenueError> {
        if orders.is_empty() {
            return Ok(Vec::new());
        }
        let resp = self
            .auth_headers(
                self.client
                    .post(format!("{}/charges/orders", self.base_url)),
            )
            .json(orders)
            .send()
            .await
            .map_err(|e| map_reqwest_error(VENUE_ID, e))?;
        let body = read_checked_body(VENUE_ID, resp).await?;
        parse_order_charges_response(&body)
    }
}

#[async_trait]
impl BrokerPortfolio for ZerodhaVenue {
    fn id(&self) -> &str {
        "zerodha"
    }

    fn name(&self) -> &str {
        "Zerodha"
    }

    async fn fetch_holdings(&self) -> Result<Vec<BrokerHolding>, VenueError> {
        self.holdings().await
    }
}

#[cfg(test)]
#[path = "zerodha_tests.rs"]
mod tests;
