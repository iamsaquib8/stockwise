//! Alpaca Markets REST execution connector (paper and live trading).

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
    Currency, ExecutionEvent, Fill, InstrumentId, Lot, Money, OrderIntent, OrderType, Position,
    Qty, Side, TimeInForce,
};

/// Alpaca paper-trading REST base URL.
pub const PAPER_BASE_URL: &str = "https://paper-api.alpaca.markets";

/// Alpaca live-trading REST base URL.
pub const LIVE_BASE_URL: &str = "https://api.alpaca.markets";

/// Alpaca API credentials loaded from the keyring.
#[derive(Clone, Deserialize)]
pub struct AlpacaCredentials {
    /// `APCA-API-KEY-ID`.
    pub api_key: Secret,
    /// `APCA-API-SECRET-KEY`.
    pub api_secret: Secret,
}

impl AlpacaCredentials {
    /// Validate that both key and secret are non-empty and not placeholders.
    pub fn validate(&self) -> Result<(), VenueError> {
        if !self.api_key.is_real() || !self.api_secret.is_real() {
            return Err(VenueError::AuthMissing("alpaca".to_string()));
        }
        Ok(())
    }
}

impl fmt::Debug for AlpacaCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AlpacaCredentials")
            .field("api_key", &self.api_key)
            .field("api_secret", &self.api_secret)
            .finish()
    }
}

/// Build the JSON payload for `POST /v2/orders`.
pub fn build_submit_body(intent: &OrderIntent) -> Result<Value, VenueError> {
    intent.validate().map_err(|e| VenueError::Rejected {
        venue: "alpaca".into(),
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
            "alpaca submit expects OrderIntent::Submit".to_string(),
        ));
    };

    let side_str = match side {
        Side::Buy => "buy",
        Side::Sell => "sell",
    };
    let tif_str = match tif {
        TimeInForce::Day => "day",
        TimeInForce::Gtc => "gtc",
        TimeInForce::Ioc => "ioc",
        TimeInForce::Fok => "fok",
    };

    let mut body = json!({
        "symbol": instrument.symbol(),
        "qty": qty.as_decimal().to_string(),
        "side": side_str,
        "time_in_force": tif_str,
        "client_order_id": client_order_id,
    });

    match order_type {
        OrderType::Market => {
            body["type"] = json!("market");
        }
        OrderType::Limit { price } => {
            body["type"] = json!("limit");
            body["limit_price"] = json!(price.as_decimal().to_string());
        }
        OrderType::Stop { trigger } => {
            body["type"] = json!("stop");
            body["stop_price"] = json!(trigger.as_decimal().to_string());
        }
        OrderType::StopLimit { trigger, limit } => {
            body["type"] = json!("stop_limit");
            body["stop_price"] = json!(trigger.as_decimal().to_string());
            body["limit_price"] = json!(limit.as_decimal().to_string());
        }
    }
    Ok(body)
}

/// Parse an Alpaca order JSON response into [`ExecutionEvent`].
pub fn parse_order_response(
    body: &str,
    fallback_client_id: &str,
) -> Result<ExecutionEvent, VenueError> {
    let val: Value =
        serde_json::from_str(body).map_err(|e| VenueError::Parse(format!("alpaca order: {e}")))?;
    let client_order_id = val
        .get("client_order_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_client_id)
        .to_string();
    let status = val
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if status == "rejected" {
        let reason = val
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("order rejected by alpaca")
            .to_string();
        return Ok(ExecutionEvent::Rejected {
            client_order_id,
            reason,
        });
    }
    if status == "canceled" || status == "cancelled" {
        return Ok(ExecutionEvent::Cancelled { client_order_id });
    }
    let venue_order_id = val
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| VenueError::Parse("alpaca order missing 'id'".to_string()))?
        .to_string();
    if status == "filled" {
        let filled_qty_opt = val
            .get("filled_qty")
            .filter(|v| !v.is_null())
            .map(|v| parse_decimal_value(v, "filled_qty"))
            .transpose()?;
        let filled_px_opt = val
            .get("filled_avg_price")
            .filter(|v| !v.is_null())
            .map(|v| parse_price_value(v, "filled_avg_price"))
            .transpose()?;
        if let (Some(fill_qty), Some(fill_price)) = (filled_qty_opt, filled_px_opt)
            && fill_qty > Decimal::ZERO
        {
            let symbol = val
                .get("symbol")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    VenueError::Parse("alpaca filled order missing 'symbol'".to_string())
                })?;
            let instrument = InstrumentId::try_new("ALPACA", symbol)
                .map_err(|e| VenueError::Parse(format!("alpaca filled order symbol: {e}")))?;
            let side = match val
                .get("side")
                .and_then(Value::as_str)
                .map(str::to_ascii_lowercase)
                .as_deref()
            {
                Some("buy") => Side::Buy,
                Some("sell") => Side::Sell,
                other => {
                    return Err(VenueError::Parse(format!(
                        "alpaca filled order missing or invalid 'side': {other:?}"
                    )));
                }
            };
            let ts_ns = val
                .get("filled_at")
                .and_then(Value::as_str)
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .and_then(|dt| dt.timestamp_nanos_opt())
                .unwrap_or_else(now_ts_ns);
            return Ok(ExecutionEvent::Filled(Fill {
                client_order_id,
                venue_order_id,
                instrument,
                side,
                fill_price,
                fill_qty: Qty::new(fill_qty),
                fee: Money::new(Decimal::ZERO, Currency::USD),
                ts_ns,
            }));
        }
    }
    Ok(ExecutionEvent::Accepted {
        client_order_id,
        venue_order_id,
    })
}

/// Parse Alpaca `GET /v2/positions` JSON array into normalized [`Position`]s.
pub fn parse_positions_response(body: &str) -> Result<Vec<Position>, VenueError> {
    let rows: Vec<Value> = serde_json::from_str(body)
        .map_err(|e| VenueError::Parse(format!("alpaca positions: {e}")))?;
    let ts_ns = now_ts_ns();
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let symbol = row
            .get("symbol")
            .and_then(Value::as_str)
            .ok_or_else(|| VenueError::Parse("alpaca position missing symbol".to_string()))?;
        let instrument = InstrumentId::try_new("ALPACA", symbol)
            .map_err(|e| VenueError::Parse(format!("alpaca position symbol: {e}")))?;
        let qty = parse_decimal_value(
            row.get("qty")
                .ok_or_else(|| VenueError::Parse("alpaca position missing qty".to_string()))?,
            "qty",
        )?;
        let side = row.get("side").and_then(Value::as_str).unwrap_or("long");
        let signed_qty = if side.eq_ignore_ascii_case("short") && qty > Decimal::ZERO {
            -qty
        } else {
            qty
        };
        let mut pos = Position::new(instrument, Currency::USD, Decimal::ONE);
        if !signed_qty.is_zero() {
            let px_val = row
                .get("avg_entry_price")
                .filter(|v| !v.is_null())
                .ok_or_else(|| {
                    VenueError::Parse(format!(
                        "alpaca position '{symbol}' has nonzero qty {signed_qty} but missing avg_entry_price"
                    ))
                })?;
            let unit_cost = parse_price_value(px_val, "avg_entry_price")?;
            pos.lots.push(Lot {
                qty: Qty::new(signed_qty),
                unit_cost,
                fee: Decimal::ZERO,
                opened_ts_ns: ts_ns,
            });
        }
        out.push(pos);
    }
    Ok(out)
}

/// Parse Alpaca `GET /v2/account` JSON response into USD cash balance [`Money`].
pub fn parse_account_balances_response(body: &str) -> Result<Vec<Money>, VenueError> {
    let val: Value = serde_json::from_str(body)
        .map_err(|e| VenueError::Parse(format!("alpaca account: {e}")))?;
    let cash_val = val
        .get("cash")
        .ok_or_else(|| VenueError::Parse("alpaca account missing cash".to_string()))?;
    let currency = val
        .get("currency")
        .and_then(Value::as_str)
        .and_then(|c| c.parse::<Currency>().ok())
        .unwrap_or(Currency::USD);
    let amount = parse_decimal_value(cash_val, "cash")?;
    Ok(vec![Money::new(amount, currency)])
}

/// Alpaca Markets execution venue (supports paper and live endpoints).
pub struct AlpacaVenue {
    base_url: String,
    paper: bool,
    creds: AlpacaCredentials,
    client: Client,
}

impl fmt::Debug for AlpacaVenue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AlpacaVenue")
            .field("base_url", &self.base_url)
            .field("paper", &self.paper)
            .field("creds", &self.creds)
            .finish()
    }
}

impl AlpacaVenue {
    /// Construct a paper or live Alpaca venue from validated credentials.
    pub fn new(creds: AlpacaCredentials, paper: bool) -> Result<Self, VenueError> {
        let base_url = if paper { PAPER_BASE_URL } else { LIVE_BASE_URL };
        Self::with_base_url(creds, base_url, paper)
    }

    /// Construct an Alpaca venue targeting a custom base URL (for testing/proxies).
    pub fn with_base_url(
        creds: AlpacaCredentials,
        base_url: impl Into<String>,
        paper: bool,
    ) -> Result<Self, VenueError> {
        creds.validate()?;
        let client = build_http_client(DEFAULT_TIMEOUT_SECS)?;
        Ok(Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            paper,
            creds,
            client,
        })
    }

    /// Whether this venue targets Alpaca paper trading.
    #[must_use]
    pub const fn is_paper(&self) -> bool {
        self.paper
    }

    /// Configured REST base URL.
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn auth_headers(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        req.header("APCA-API-KEY-ID", self.creds.api_key.expose())
            .header("APCA-API-SECRET-KEY", self.creds.api_secret.expose())
    }
}

#[async_trait]
impl ExecutionVenue for AlpacaVenue {
    fn id(&self) -> &str {
        "alpaca"
    }

    async fn submit(&self, intent: &OrderIntent) -> Result<ExecutionEvent, VenueError> {
        let payload = build_submit_body(intent)?;
        let resp = self
            .auth_headers(self.client.post(format!("{}/v2/orders", self.base_url)))
            .json(&payload)
            .send()
            .await
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        let body = read_checked_body(self.id(), resp).await?;
        parse_order_response(&body, intent.client_order_id())
    }

    async fn cancel(&self, client_order_id: &str) -> Result<ExecutionEvent, VenueError> {
        let lookup_resp = self
            .auth_headers(
                self.client
                    .get(format!("{}/v2/orders:by_client_order_id", self.base_url)),
            )
            .query(&[("client_order_id", client_order_id)])
            .send()
            .await
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        let lookup_body = read_checked_body(self.id(), lookup_resp).await?;
        let val: Value = serde_json::from_str(&lookup_body)
            .map_err(|e| VenueError::Parse(format!("alpaca order lookup: {e}")))?;
        let venue_id = val
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| VenueError::Parse("alpaca lookup missing 'id'".to_string()))?;

        let resp = self
            .auth_headers(
                self.client
                    .delete(format!("{}/v2/orders/{venue_id}", self.base_url)),
            )
            .send()
            .await
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        let _ = read_checked_body(self.id(), resp).await?;
        Ok(ExecutionEvent::Cancelled {
            client_order_id: client_order_id.to_string(),
        })
    }

    async fn positions(&self) -> Result<Vec<Position>, VenueError> {
        let resp = self
            .auth_headers(self.client.get(format!("{}/v2/positions", self.base_url)))
            .send()
            .await
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        let body = read_checked_body(self.id(), resp).await?;
        parse_positions_response(&body)
    }

    async fn balances(&self) -> Result<Vec<Money>, VenueError> {
        let resp = self
            .auth_headers(self.client.get(format!("{}/v2/account", self.base_url)))
            .send()
            .await
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        let body = read_checked_body(self.id(), resp).await?;
        parse_account_balances_response(&body)
    }
}
