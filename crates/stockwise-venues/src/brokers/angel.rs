//! Angel One SmartAPI execution connector.

use crate::http::{
    DEFAULT_TIMEOUT_SECS, build_http_client, map_reqwest_error, now_ts_ns, parse_decimal_value,
    parse_price_value, read_checked_body,
};
use crate::instruments::{InstrumentList, ListBroker, Listing};
use crate::secrets::Secret;
use crate::traits::{ExecutionVenue, VenueError};
use async_trait::async_trait;
use chrono::Utc;
use reqwest::Client;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Value, json};
use std::fmt;
use stockwise_types::{
    Currency, ExecutionEvent, InstrumentId, Lot, Money, OrderIntent, OrderType, Position, Qty,
    Side, TimeInForce,
};

/// Default Angel One SmartAPI base URL.
pub const DEFAULT_BASE_URL: &str = "https://apiconnect.angelone.in";

/// Angel One SmartAPI credentials stored in the keyring under `venue:angel`.
#[derive(Clone, Deserialize)]
pub struct AngelCredentials {
    /// SmartAPI `X-PrivateKey`.
    pub api_key: Secret,
    /// Session JWT bearer token.
    pub jwt_token: Secret,
    /// Optional client local IP header value.
    #[serde(default = "default_ip")]
    pub client_local_ip: String,
    /// Optional client public IP header value.
    #[serde(default = "default_ip")]
    pub client_public_ip: String,
    /// Optional MAC address header value.
    #[serde(default = "default_mac")]
    pub mac_address: String,
}

fn default_ip() -> String {
    "127.0.0.1".to_string()
}

fn default_mac() -> String {
    "00:00:00:00:00:00".to_string()
}

impl AngelCredentials {
    /// Validate that `api_key` and `jwt_token` are non-empty and not placeholders.
    pub fn validate(&self) -> Result<(), VenueError> {
        if !self.api_key.is_real() || !self.jwt_token.is_real() {
            return Err(VenueError::AuthMissing("angel".to_string()));
        }
        Ok(())
    }
}

impl fmt::Debug for AngelCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AngelCredentials")
            .field("api_key", &self.api_key)
            .field("jwt_token", &self.jwt_token)
            .field("client_local_ip", &self.client_local_ip)
            .field("client_public_ip", &self.client_public_ip)
            .finish()
    }
}

/// Build the JSON payload for Angel One `placeOrder`.
/// `listing` is the share being ordered, as the broker lists it.
pub fn build_submit_body(listing: &Listing, intent: &OrderIntent) -> Result<Value, VenueError> {
    intent.validate().map_err(|e| VenueError::Rejected {
        venue: "angel".into(),
        reason: e.to_string(),
    })?;
    let OrderIntent::Submit {
        client_order_id,
        side,
        qty,
        order_type,
        tif,
        ..
    } = intent
    else {
        return Err(VenueError::Unsupported(
            "angel submit expects OrderIntent::Submit".to_string(),
        ));
    };

    let tx_type = match side {
        Side::Buy => "BUY",
        Side::Sell => "SELL",
    };
    let duration = match tif {
        TimeInForce::Day => "DAY",
        TimeInForce::Ioc => "IOC",
        other => {
            return Err(VenueError::Unsupported(format!(
                "angel time-in-force '{other:?}' is not supported (expected Day or Ioc)"
            )));
        }
    };
    let (ord_type, price, trigger) = match order_type {
        OrderType::Market => ("MARKET", "0".to_string(), "0".to_string()),
        OrderType::Limit { price } => ("LIMIT", price.as_decimal().to_string(), "0".to_string()),
        OrderType::Stop { trigger } => (
            "STOPLOSS_MARKET",
            "0".to_string(),
            trigger.as_decimal().to_string(),
        ),
        OrderType::StopLimit { trigger, limit } => (
            "STOPLOSS_LIMIT",
            limit.as_decimal().to_string(),
            trigger.as_decimal().to_string(),
        ),
    };

    let qty_int = super::checked_integer_qty("angel", qty)?;
    Ok(json!({
        "variety": "NORMAL",
        "tradingsymbol": listing.trading_symbol,
        "symboltoken": listing.id,
        "transactiontype": tx_type,
        "exchange": listing.exchange.as_str(),
        "ordertype": ord_type,
        "producttype": "DELIVERY",
        "duration": duration,
        "price": price,
        "triggerprice": trigger,
        "quantity": qty_int.to_string(),
        "ordertag": client_order_id.chars().take(20).collect::<String>(),
    }))
}

/// Parse an Angel One order placement response into [`ExecutionEvent`].
pub fn parse_order_response(
    body: &str,
    client_order_id: &str,
) -> Result<ExecutionEvent, VenueError> {
    let val: Value =
        serde_json::from_str(body).map_err(|e| VenueError::Parse(format!("angel order: {e}")))?;
    if val.get("status").and_then(Value::as_bool) == Some(false) {
        let reason = val
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("angel order rejected")
            .to_string();
        return Ok(ExecutionEvent::Rejected {
            client_order_id: client_order_id.to_string(),
            reason,
        });
    }
    let venue_order_id = val
        .pointer("/data/orderid")
        .and_then(Value::as_str)
        .ok_or_else(|| VenueError::Parse("angel order missing data.orderid".to_string()))?
        .to_string();
    Ok(ExecutionEvent::Accepted {
        client_order_id: client_order_id.to_string(),
        venue_order_id,
    })
}

/// Parse an Angel One cancel order JSON response into [`ExecutionEvent`].
pub fn parse_cancel_response(
    body: &str,
    client_order_id: &str,
) -> Result<ExecutionEvent, VenueError> {
    let val: Value =
        serde_json::from_str(body).map_err(|e| VenueError::Parse(format!("angel cancel: {e}")))?;
    match val.get("status").and_then(Value::as_bool) {
        Some(true) => Ok(ExecutionEvent::Cancelled {
            client_order_id: client_order_id.to_string(),
        }),
        Some(false) => {
            let reason = val
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("angel cancel rejected")
                .to_string();
            Err(VenueError::Rejected {
                venue: "angel".to_string(),
                reason,
            })
        }
        None => Err(VenueError::Parse(
            "angel cancel missing boolean 'status' field".to_string(),
        )),
    }
}

/// Parse Angel One `getPosition` response into [`Position`]s.
pub fn parse_positions_response(body: &str) -> Result<Vec<Position>, VenueError> {
    let val: Value = serde_json::from_str(body)
        .map_err(|e| VenueError::Parse(format!("angel positions: {e}")))?;
    if val.get("status").and_then(Value::as_bool) == Some(false) {
        let reason = val
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("angel positions request rejected")
            .to_string();
        return Err(VenueError::Rejected {
            venue: "angel".to_string(),
            reason,
        });
    }
    let Some(rows) = val.pointer("/data").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let ts_ns = now_ts_ns();
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let qty_val = match row.get("netqty") {
            Some(v) => v,
            None => continue,
        };
        let qty = parse_decimal_value(qty_val, "netqty")?;
        if qty.is_zero() {
            continue;
        }
        let exch = row.get("exchange").and_then(Value::as_str).unwrap_or("NSE");
        let sym = row
            .get("tradingsymbol")
            .and_then(Value::as_str)
            .ok_or_else(|| VenueError::Parse("angel position missing tradingsymbol".to_string()))?;
        let instrument = InstrumentId::try_new(exch, sym)
            .map_err(|e| VenueError::Parse(format!("angel position symbol: {e}")))?;
        let mut pos = Position::new(instrument, Currency::INR, Decimal::ONE);
        if let Some(avg_val) = row.get("avgnetprice") {
            let d = parse_decimal_value(avg_val, "avgnetprice")?;
            if d > Decimal::ZERO {
                let unit_cost = parse_price_value(avg_val, "avgnetprice")?;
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

/// Parse Angel One `getRMS` response into INR available cash balance.
pub fn parse_rms_balances_response(body: &str) -> Result<Vec<Money>, VenueError> {
    let val: Value =
        serde_json::from_str(body).map_err(|e| VenueError::Parse(format!("angel rms: {e}")))?;
    let cash_val = val
        .pointer("/data/availablecash")
        .or_else(|| val.pointer("/data/net"))
        .ok_or_else(|| VenueError::Parse("angel rms missing data.availablecash".to_string()))?;
    let amount = parse_decimal_value(cash_val, "availablecash")?;
    Ok(vec![Money::new(amount, Currency::INR)])
}

/// Angel One SmartAPI execution venue.
pub struct AngelVenue {
    base_url: String,
    creds: AngelCredentials,
    client: Client,
    instruments: InstrumentList,
}

impl fmt::Debug for AngelVenue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AngelVenue")
            .field("base_url", &self.base_url)
            .field("creds", &self.creds)
            .finish()
    }
}

impl AngelVenue {
    /// Construct an Angel One venue targeting [`DEFAULT_BASE_URL`].
    pub fn new(creds: AngelCredentials) -> Result<Self, VenueError> {
        Self::with_base_url(creds, DEFAULT_BASE_URL)
    }

    /// Construct an Angel One venue targeting a custom base URL.
    pub fn with_base_url(
        creds: AngelCredentials,
        base_url: impl Into<String>,
    ) -> Result<Self, VenueError> {
        creds.validate()?;
        let client = build_http_client(DEFAULT_TIMEOUT_SECS)?;
        Ok(Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            creds,
            client,
            instruments: InstrumentList::new(ListBroker::Angel)?,
        })
    }

    /// Look instrument ids up in `instruments` instead of the broker's published list.
    #[must_use]
    pub fn with_instruments(mut self, instruments: InstrumentList) -> Self {
        self.instruments = instruments;
        self
    }

    fn auth_headers(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        req.header(
            "Authorization",
            format!("Bearer {}", self.creds.jwt_token.expose()),
        )
        .header("X-PrivateKey", self.creds.api_key.expose())
        .header("X-UserType", "USER")
        .header("X-SourceID", "WEB")
        .header("X-ClientLocalIP", &self.creds.client_local_ip)
        .header("X-ClientPublicIP", &self.creds.client_public_ip)
        .header("X-MACAddress", &self.creds.mac_address)
        .header("Accept", "application/json")
    }
}

#[async_trait]
impl ExecutionVenue for AngelVenue {
    fn id(&self) -> &str {
        "angel"
    }

    async fn submit(&self, intent: &OrderIntent) -> Result<ExecutionEvent, VenueError> {
        let listing = self.instruments.resolve(intent, Utc::now()).await?;
        let payload = build_submit_body(&listing, intent)?;
        let resp = self
            .auth_headers(self.client.post(format!(
                "{}/rest/secure/angelbroking/order/v1/placeOrder",
                self.base_url
            )))
            .json(&payload)
            .send()
            .await
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        let body = read_checked_body(self.id(), resp).await?;
        parse_order_response(&body, intent.client_order_id())
    }

    async fn cancel(&self, client_order_id: &str) -> Result<ExecutionEvent, VenueError> {
        let payload = json!({
            "variety": "NORMAL",
            "orderid": client_order_id,
        });
        let resp = self
            .auth_headers(self.client.post(format!(
                "{}/rest/secure/angelbroking/order/v1/cancelOrder",
                self.base_url
            )))
            .json(&payload)
            .send()
            .await
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        let body = read_checked_body(self.id(), resp).await?;
        parse_cancel_response(&body, client_order_id)
    }

    async fn positions(&self) -> Result<Vec<Position>, VenueError> {
        let resp = self
            .auth_headers(self.client.get(format!(
                "{}/rest/secure/angelbroking/order/v1/getPosition",
                self.base_url
            )))
            .send()
            .await
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        let body = read_checked_body(self.id(), resp).await?;
        parse_positions_response(&body)
    }

    async fn balances(&self) -> Result<Vec<Money>, VenueError> {
        let resp = self
            .auth_headers(self.client.get(format!(
                "{}/rest/secure/angelbroking/user/v1/getRMS",
                self.base_url
            )))
            .send()
            .await
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        let body = read_checked_body(self.id(), resp).await?;
        parse_rms_balances_response(&body)
    }
}
