//! Upstox API v2 execution connector.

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

/// Default Upstox API v2 base URL.
pub const DEFAULT_BASE_URL: &str = "https://api.upstox.com";

/// Upstox v2 credentials stored in the keyring under `venue:upstox`.
#[derive(Clone, Deserialize)]
pub struct UpstoxCredentials {
    /// Daily OAuth bearer access token.
    pub access_token: Secret,
}

impl UpstoxCredentials {
    /// Validate that `access_token` is non-empty and not a placeholder.
    pub fn validate(&self) -> Result<(), VenueError> {
        if !self.access_token.is_real() {
            return Err(VenueError::AuthMissing("upstox".to_string()));
        }
        Ok(())
    }
}

impl fmt::Debug for UpstoxCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpstoxCredentials")
            .field("access_token", &self.access_token)
            .finish()
    }
}

fn decimal_to_json_number(d: Decimal, field: &str) -> Result<Value, VenueError> {
    let num: serde_json::Number = d
        .normalize()
        .to_string()
        .parse()
        .map_err(|e| VenueError::Parse(format!("upstox numeric '{field}': {e}")))?;
    Ok(Value::Number(num))
}

/// Build the JSON payload for `POST /v2/order/place`.
/// `listing` is the share being ordered, as the broker lists it.
pub fn build_submit_body(listing: &Listing, intent: &OrderIntent) -> Result<Value, VenueError> {
    intent.validate().map_err(|e| VenueError::Rejected {
        venue: "upstox".into(),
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
            "upstox submit expects OrderIntent::Submit".to_string(),
        ));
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
                "upstox time-in-force '{other:?}' is not supported (expected Day or Ioc)"
            )));
        }
    };
    let qty_int = super::checked_integer_qty("upstox", qty)?;
    let (ord_type, price, trigger) = match order_type {
        OrderType::Market => ("MARKET", Decimal::ZERO, Decimal::ZERO),
        OrderType::Limit { price } => ("LIMIT", price.as_decimal(), Decimal::ZERO),
        OrderType::Stop { trigger } => ("SL-M", Decimal::ZERO, trigger.as_decimal()),
        OrderType::StopLimit { trigger, limit } => ("SL", limit.as_decimal(), trigger.as_decimal()),
    };

    Ok(json!({
        "quantity": qty_int,
        "product": "D",
        "validity": validity,
        "price": decimal_to_json_number(price, "price")?,
        "tag": client_order_id.chars().take(20).collect::<String>(),
        "instrument_token": listing.id,
        "order_type": ord_type,
        "transaction_type": tx_type,
        "disclosed_quantity": 0,
        "trigger_price": decimal_to_json_number(trigger, "trigger_price")?,
        "is_amo": false,
    }))
}

/// Parse an Upstox order placement JSON response into [`ExecutionEvent`].
pub fn parse_order_response(
    body: &str,
    client_order_id: &str,
) -> Result<ExecutionEvent, VenueError> {
    let val: Value =
        serde_json::from_str(body).map_err(|e| VenueError::Parse(format!("upstox order: {e}")))?;
    if val.get("status").and_then(Value::as_str) == Some("error") {
        let reason = val
            .pointer("/errors/0/message")
            .and_then(Value::as_str)
            .unwrap_or("upstox order rejected")
            .to_string();
        return Ok(ExecutionEvent::Rejected {
            client_order_id: client_order_id.to_string(),
            reason,
        });
    }
    let venue_order_id = val
        .pointer("/data/order_id")
        .and_then(Value::as_str)
        .ok_or_else(|| VenueError::Parse("upstox order missing data.order_id".to_string()))?
        .to_string();
    Ok(ExecutionEvent::Accepted {
        client_order_id: client_order_id.to_string(),
        venue_order_id,
    })
}

/// Parse an Upstox cancel order JSON response into [`ExecutionEvent`].
pub fn parse_cancel_response(
    body: &str,
    client_order_id: &str,
) -> Result<ExecutionEvent, VenueError> {
    let val: Value =
        serde_json::from_str(body).map_err(|e| VenueError::Parse(format!("upstox cancel: {e}")))?;
    match val.get("status").and_then(Value::as_str) {
        Some("success") => Ok(ExecutionEvent::Cancelled {
            client_order_id: client_order_id.to_string(),
        }),
        Some("error") => {
            let reason = val
                .pointer("/errors/0/message")
                .and_then(Value::as_str)
                .unwrap_or("upstox cancel rejected")
                .to_string();
            Err(VenueError::Rejected {
                venue: "upstox".to_string(),
                reason,
            })
        }
        _ => Err(VenueError::Parse(
            "upstox cancel missing or unexpected 'status' field".to_string(),
        )),
    }
}

/// Parse Upstox `GET /v2/portfolio/short-term-positions` response into [`Position`]s.
pub fn parse_positions_response(body: &str) -> Result<Vec<Position>, VenueError> {
    let val: Value = serde_json::from_str(body)
        .map_err(|e| VenueError::Parse(format!("upstox positions: {e}")))?;
    let rows = val
        .pointer("/data")
        .and_then(Value::as_array)
        .ok_or_else(|| VenueError::Parse("upstox positions missing data array".to_string()))?;
    let ts_ns = now_ts_ns();
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let qty = parse_decimal_value(
            row.get("quantity")
                .ok_or_else(|| VenueError::Parse("upstox position missing quantity".to_string()))?,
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
                VenueError::Parse("upstox position missing tradingsymbol".to_string())
            })?;
        let instrument = InstrumentId::try_new(exch, sym)
            .map_err(|e| VenueError::Parse(format!("upstox position symbol: {e}")))?;
        let multiplier = match row.get("multiplier").filter(|v| !v.is_null()) {
            Some(v) => {
                let m = parse_decimal_value(v, "multiplier")?;
                if m <= Decimal::ZERO {
                    return Err(VenueError::Parse(format!(
                        "upstox position multiplier must be positive, got {m}"
                    )));
                }
                m
            }
            None => Decimal::ONE,
        };
        let mut pos = Position::new(instrument, Currency::INR, multiplier);
        let mut resolved_price = None;
        if let Some(avg_val) = row.get("average_price").filter(|v| !v.is_null()) {
            let d = parse_decimal_value(avg_val, "average_price")?;
            if d > Decimal::ZERO {
                resolved_price = Some((avg_val, "average_price"));
            }
        }
        if resolved_price.is_none() {
            let fallback_field = if qty > Decimal::ZERO {
                "buy_price"
            } else {
                "sell_price"
            };
            if let Some(fb_val) = row.get(fallback_field).filter(|v| !v.is_null()) {
                let d = parse_decimal_value(fb_val, fallback_field)?;
                if d > Decimal::ZERO {
                    resolved_price = Some((fb_val, fallback_field));
                }
            }
        }
        let Some((px_val, field)) = resolved_price else {
            return Err(VenueError::Parse(format!(
                "upstox position for {exch}:{sym} has nonzero qty {qty} but no valid positive average_price or {}",
                if qty > Decimal::ZERO {
                    "buy_price"
                } else {
                    "sell_price"
                }
            )));
        };
        let unit_cost = parse_price_value(px_val, field)?;
        pos.lots.push(Lot {
            qty: Qty::new(qty),
            unit_cost,
            fee: Decimal::ZERO,
            opened_ts_ns: ts_ns,
        });
        out.push(pos);
    }
    Ok(out)
}

/// Parse Upstox `GET /v2/user/get-funds-and-margin` response into INR available balance.
pub fn parse_funds_response(body: &str) -> Result<Vec<Money>, VenueError> {
    let val: Value =
        serde_json::from_str(body).map_err(|e| VenueError::Parse(format!("upstox funds: {e}")))?;
    let cash_val = val
        .pointer("/data/equity/available_margin")
        .ok_or_else(|| {
            VenueError::Parse("upstox funds missing data.equity.available_margin".to_string())
        })?;
    let amount = parse_decimal_value(cash_val, "available_margin")?;
    Ok(vec![Money::new(amount, Currency::INR)])
}

/// Upstox API v2 execution venue.
pub struct UpstoxVenue {
    base_url: String,
    creds: UpstoxCredentials,
    client: Client,
    instruments: InstrumentList,
}

impl fmt::Debug for UpstoxVenue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpstoxVenue")
            .field("base_url", &self.base_url)
            .field("creds", &self.creds)
            .finish()
    }
}

impl UpstoxVenue {
    /// Construct an Upstox venue targeting [`DEFAULT_BASE_URL`].
    pub fn new(creds: UpstoxCredentials) -> Result<Self, VenueError> {
        Self::with_base_url(creds, DEFAULT_BASE_URL)
    }

    /// Construct an Upstox venue targeting a custom base URL.
    pub fn with_base_url(
        creds: UpstoxCredentials,
        base_url: impl Into<String>,
    ) -> Result<Self, VenueError> {
        creds.validate()?;
        let client = build_http_client(DEFAULT_TIMEOUT_SECS)?;
        Ok(Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            creds,
            client,
            instruments: InstrumentList::new(ListBroker::Upstox)?,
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
            format!("Bearer {}", self.creds.access_token.expose()),
        )
        .header("Accept", "application/json")
    }
}

#[async_trait]
impl ExecutionVenue for UpstoxVenue {
    fn id(&self) -> &str {
        "upstox"
    }

    async fn submit(&self, intent: &OrderIntent) -> Result<ExecutionEvent, VenueError> {
        let listing = self.instruments.resolve(intent, Utc::now()).await?;
        let payload = build_submit_body(&listing, intent)?;
        let resp = self
            .auth_headers(
                self.client
                    .post(format!("{}/v2/order/place", self.base_url)),
            )
            .json(&payload)
            .send()
            .await
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        let body = read_checked_body(self.id(), resp).await?;
        parse_order_response(&body, intent.client_order_id())
    }

    async fn cancel(&self, client_order_id: &str) -> Result<ExecutionEvent, VenueError> {
        let resp = self
            .auth_headers(
                self.client
                    .delete(format!("{}/v2/order/cancel", self.base_url)),
            )
            .query(&[("order_id", client_order_id)])
            .send()
            .await
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        let body = read_checked_body(self.id(), resp).await?;
        parse_cancel_response(&body, client_order_id)
    }

    async fn positions(&self) -> Result<Vec<Position>, VenueError> {
        let resp = self
            .auth_headers(self.client.get(format!(
                "{}/v2/portfolio/short-term-positions",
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
            .auth_headers(
                self.client
                    .get(format!("{}/v2/user/get-funds-and-margin", self.base_url)),
            )
            .send()
            .await
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        let body = read_checked_body(self.id(), resp).await?;
        parse_funds_response(&body)
    }
}
