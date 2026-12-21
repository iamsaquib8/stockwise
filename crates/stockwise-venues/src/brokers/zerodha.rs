//! Zerodha Kite Connect v3 execution connector.

use crate::http::{
    DEFAULT_TIMEOUT_SECS, build_http_client, map_reqwest_error, now_ts_ns, parse_decimal_value,
    parse_price_value, read_checked_body, sha256_hex,
};
use crate::secrets::Secret;
use crate::traits::{ExecutionVenue, VenueError};
use async_trait::async_trait;
use reqwest::Client;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::Value;
use std::fmt;
use stockwise_types::{
    Currency, ExecutionEvent, InstrumentId, Lot, Money, OrderIntent, OrderType, Position, Qty,
    Side, TimeInForce,
};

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
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        let body = read_checked_body(self.id(), resp).await?;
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
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        let body = read_checked_body(self.id(), resp).await?;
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
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        let body = read_checked_body(self.id(), resp).await?;
        parse_positions_response(&body)
    }

    async fn balances(&self) -> Result<Vec<Money>, VenueError> {
        let resp = self
            .auth_headers(self.client.get(format!("{}/user/margins", self.base_url)))
            .send()
            .await
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        let body = read_checked_body(self.id(), resp).await?;
        parse_margins_response(&body)
    }
}
