//! Fyers API v3 execution connector.

use crate::http::{
    DEFAULT_TIMEOUT_SECS, build_http_client, map_reqwest_error, now_ts_ns, parse_decimal_value,
    parse_price_value, read_checked_body,
};
use crate::secrets::Secret;
use crate::traits::{ExecutionVenue, VenueError};
use async_trait::async_trait;
use reqwest::Client;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Value, json};
use std::fmt;
use stockwise_types::{
    Currency, ExecutionEvent, InstrumentId, Lot, Money, OrderIntent, OrderType, Position, Qty,
    Side, TimeInForce,
};

/// Default Fyers API v3 base URL.
pub const DEFAULT_BASE_URL: &str = "https://api-t1.fyers.in";

/// Fyers v3 credentials stored in the keyring under `venue:fyers`.
#[derive(Clone, Deserialize)]
pub struct FyersCredentials {
    /// Fyers App ID (e.g. `XXXX-100`).
    pub app_id: Secret,
    /// Fyers daily access token.
    pub access_token: Secret,
}

impl FyersCredentials {
    /// Validate that `app_id` and `access_token` are non-empty and not placeholders.
    pub fn validate(&self) -> Result<(), VenueError> {
        if !self.app_id.is_real() || !self.access_token.is_real() {
            return Err(VenueError::AuthMissing("fyers".to_string()));
        }
        Ok(())
    }
}

impl fmt::Debug for FyersCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FyersCredentials")
            .field("app_id", &self.app_id)
            .field("access_token", &self.access_token)
            .finish()
    }
}

/// Build the JSON payload for `POST /api/v3/orders/sync`.
pub fn build_submit_body(intent: &OrderIntent) -> Result<Value, VenueError> {
    intent.validate().map_err(|e| VenueError::Rejected {
        venue: "fyers".into(),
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
            "fyers submit expects OrderIntent::Submit".to_string(),
        ));
    };

    let side_code = match side {
        Side::Buy => 1,
        Side::Sell => -1,
    };
    let validity = match tif {
        TimeInForce::Day => "DAY",
        TimeInForce::Ioc => "IOC",
        other => {
            return Err(VenueError::Unsupported(format!(
                "fyers time-in-force '{other:?}' is not supported (expected Day or Ioc)"
            )));
        }
    };
    let (type_code, limit_px, stop_px) = match order_type {
        OrderType::Limit { price } => (1, price.as_decimal().to_string(), "0".to_string()),
        OrderType::Market => (2, "0".to_string(), "0".to_string()),
        OrderType::Stop { trigger } => (3, "0".to_string(), trigger.as_decimal().to_string()),
        OrderType::StopLimit { trigger, limit } => (
            4,
            limit.as_decimal().to_string(),
            trigger.as_decimal().to_string(),
        ),
    };
    let qty_int = super::checked_integer_qty("fyers", qty)?;
    let symbol = format!("{}:{}", instrument.venue(), instrument.symbol());

    Ok(json!({
        "symbol": symbol,
        "qty": qty_int.to_string(),
        "type": type_code,
        "side": side_code,
        "productType": "CNC",
        "limitPrice": limit_px,
        "stopPrice": stop_px,
        "validity": validity,
        "disclosedQty": 0,
        "offlineOrder": false,
        "orderTag": client_order_id.chars().take(20).collect::<String>(),
    }))
}

/// Parse a Fyers order placement JSON response into [`ExecutionEvent`].
pub fn parse_order_response(
    body: &str,
    client_order_id: &str,
) -> Result<ExecutionEvent, VenueError> {
    let val: Value =
        serde_json::from_str(body).map_err(|e| VenueError::Parse(format!("fyers order: {e}")))?;
    if val.get("s").and_then(Value::as_str) == Some("error") {
        let reason = val
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("fyers order rejected")
            .to_string();
        return Ok(ExecutionEvent::Rejected {
            client_order_id: client_order_id.to_string(),
            reason,
        });
    }
    let venue_order_id = val
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| VenueError::Parse("fyers order missing 'id'".to_string()))?
        .to_string();
    Ok(ExecutionEvent::Accepted {
        client_order_id: client_order_id.to_string(),
        venue_order_id,
    })
}

/// Parse a Fyers cancel order JSON response into [`ExecutionEvent`].
pub fn parse_cancel_response(
    body: &str,
    client_order_id: &str,
) -> Result<ExecutionEvent, VenueError> {
    let val: Value =
        serde_json::from_str(body).map_err(|e| VenueError::Parse(format!("fyers cancel: {e}")))?;
    match val.get("s").and_then(Value::as_str) {
        Some("ok") => Ok(ExecutionEvent::Cancelled {
            client_order_id: client_order_id.to_string(),
        }),
        Some("error") => {
            let reason = val
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("fyers cancel rejected")
                .to_string();
            Err(VenueError::Rejected {
                venue: "fyers".to_string(),
                reason,
            })
        }
        _ => Err(VenueError::Parse(
            "fyers cancel missing or unexpected 's' status".to_string(),
        )),
    }
}

/// Parse Fyers `GET /api/v3/positions` response using `netPositions`.
pub fn parse_positions_response(body: &str) -> Result<Vec<Position>, VenueError> {
    let val: Value = serde_json::from_str(body)
        .map_err(|e| VenueError::Parse(format!("fyers positions: {e}")))?;
    let rows = val
        .get("netPositions")
        .and_then(Value::as_array)
        .ok_or_else(|| VenueError::Parse("fyers positions missing netPositions".to_string()))?;
    let ts_ns = now_ts_ns();
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let qty = parse_decimal_value(
            row.get("netQty")
                .ok_or_else(|| VenueError::Parse("fyers position missing netQty".to_string()))?,
            "netQty",
        )?;
        if qty.is_zero() {
            continue;
        }
        let raw_sym = row
            .get("symbol")
            .and_then(Value::as_str)
            .ok_or_else(|| VenueError::Parse("fyers position missing symbol".to_string()))?;
        let instrument: InstrumentId = raw_sym
            .parse()
            .map_err(|e| VenueError::Parse(format!("fyers position symbol: {e}")))?;
        let mut pos = Position::new(instrument, Currency::INR, Decimal::ONE);
        if let Some(avg_val) = row.get("netAvg") {
            let d = parse_decimal_value(avg_val, "netAvg")?;
            if d > Decimal::ZERO {
                let unit_cost = parse_price_value(avg_val, "netAvg")?;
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

/// Parse Fyers `GET /api/v3/funds` response into INR available balance.
pub fn parse_funds_response(body: &str) -> Result<Vec<Money>, VenueError> {
    let val: Value =
        serde_json::from_str(body).map_err(|e| VenueError::Parse(format!("fyers funds: {e}")))?;
    let rows = val
        .get("fund_limit")
        .and_then(Value::as_array)
        .ok_or_else(|| VenueError::Parse("fyers funds missing fund_limit".to_string()))?;
    let available = rows
        .iter()
        .find(|row| {
            row.get("title")
                .and_then(Value::as_str)
                .is_some_and(|t| t.eq_ignore_ascii_case("Available Balance"))
        })
        .or_else(|| rows.first())
        .and_then(|row| row.get("equityAmount"))
        .ok_or_else(|| VenueError::Parse("fyers funds missing equityAmount".to_string()))?;
    let amount = parse_decimal_value(available, "equityAmount")?;
    Ok(vec![Money::new(amount, Currency::INR)])
}

/// Fyers API v3 execution venue.
pub struct FyersVenue {
    base_url: String,
    creds: FyersCredentials,
    client: Client,
}

impl fmt::Debug for FyersVenue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FyersVenue")
            .field("base_url", &self.base_url)
            .field("creds", &self.creds)
            .finish()
    }
}

impl FyersVenue {
    /// Construct a Fyers venue targeting [`DEFAULT_BASE_URL`].
    pub fn new(creds: FyersCredentials) -> Result<Self, VenueError> {
        Self::with_base_url(creds, DEFAULT_BASE_URL)
    }

    /// Construct a Fyers venue targeting a custom base URL.
    pub fn with_base_url(
        creds: FyersCredentials,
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
        let auth = format!(
            "{}:{}",
            self.creds.app_id.expose(),
            self.creds.access_token.expose()
        );
        req.header("Authorization", auth)
            .header("Accept", "application/json")
    }
}

#[async_trait]
impl ExecutionVenue for FyersVenue {
    fn id(&self) -> &str {
        "fyers"
    }

    async fn submit(&self, intent: &OrderIntent) -> Result<ExecutionEvent, VenueError> {
        let payload = build_submit_body(intent)?;
        let resp = self
            .auth_headers(
                self.client
                    .post(format!("{}/api/v3/orders/sync", self.base_url)),
            )
            .json(&payload)
            .send()
            .await
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        let body = read_checked_body(self.id(), resp).await?;
        parse_order_response(&body, intent.client_order_id())
    }

    async fn cancel(&self, client_order_id: &str) -> Result<ExecutionEvent, VenueError> {
        let payload = json!({ "id": client_order_id });
        let resp = self
            .auth_headers(
                self.client
                    .delete(format!("{}/api/v3/orders/sync", self.base_url)),
            )
            .json(&payload)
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
                    .get(format!("{}/api/v3/positions", self.base_url)),
            )
            .send()
            .await
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        let body = read_checked_body(self.id(), resp).await?;
        parse_positions_response(&body)
    }

    async fn balances(&self) -> Result<Vec<Money>, VenueError> {
        let resp = self
            .auth_headers(self.client.get(format!("{}/api/v3/funds", self.base_url)))
            .send()
            .await
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        let body = read_checked_body(self.id(), resp).await?;
        parse_funds_response(&body)
    }
}
