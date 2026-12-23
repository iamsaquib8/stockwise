//! Dhan API v2 execution connector.

use crate::http::{
    DEFAULT_TIMEOUT_SECS, build_http_client, map_reqwest_error, now_ts_ns, parse_decimal_value,
    parse_price_value, read_checked_body,
};
use crate::instruments::{Exchange, InstrumentList, ListBroker, Listing};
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

/// Default Dhan API v2 base URL.
pub const DEFAULT_BASE_URL: &str = "https://api.dhan.co";

/// Dhan v2 credentials stored in the keyring under `venue:dhan`.
#[derive(Clone, Deserialize)]
pub struct DhanCredentials {
    /// Dhan client ID.
    pub client_id: Secret,
    /// Dhan 24-hour JWT access token.
    pub access_token: Secret,
}

impl DhanCredentials {
    /// Validate that `client_id` and `access_token` are non-empty and not placeholders.
    pub fn validate(&self) -> Result<(), VenueError> {
        if !self.client_id.is_real() || !self.access_token.is_real() {
            return Err(VenueError::AuthMissing("dhan".to_string()));
        }
        Ok(())
    }
}

impl fmt::Debug for DhanCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DhanCredentials")
            .field("client_id", &self.client_id)
            .field("access_token", &self.access_token)
            .finish()
    }
}

/// Build the JSON payload for `POST /v2/orders`.
/// `listing` is the share being ordered, as the broker lists it.
pub fn build_submit_body(
    client_id: &str,
    listing: &Listing,
    intent: &OrderIntent,
) -> Result<Value, VenueError> {
    intent.validate().map_err(|e| VenueError::Rejected {
        venue: "dhan".into(),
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
            "dhan submit expects OrderIntent::Submit".to_string(),
        ));
    };

    let segment = match listing.exchange {
        Exchange::Nse => "NSE_EQ",
        Exchange::Bse => "BSE_EQ",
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
                "dhan time-in-force '{other:?}' is not supported (expected Day or Ioc)"
            )));
        }
    };
    let (ord_type, price, trigger) = match order_type {
        OrderType::Market => ("MARKET", "0".to_string(), "0".to_string()),
        OrderType::Limit { price } => ("LIMIT", price.as_decimal().to_string(), "0".to_string()),
        OrderType::Stop { trigger } => (
            "STOP_LOSS_MARKET",
            "0".to_string(),
            trigger.as_decimal().to_string(),
        ),
        OrderType::StopLimit { trigger, limit } => (
            "STOP_LOSS",
            limit.as_decimal().to_string(),
            trigger.as_decimal().to_string(),
        ),
    };

    let qty_int = super::checked_integer_qty("dhan", qty)?;
    Ok(json!({
        "dhanClientId": client_id,
        "correlationId": client_order_id,
        "transactionType": tx_type,
        "exchangeSegment": segment,
        "productType": "CNC",
        "orderType": ord_type,
        "validity": validity,
        "securityId": listing.id,
        "quantity": qty_int.to_string(),
        "price": price,
        "triggerPrice": trigger,
    }))
}

/// Parse a Dhan order placement JSON response into [`ExecutionEvent`].
pub fn parse_order_response(
    body: &str,
    client_order_id: &str,
) -> Result<ExecutionEvent, VenueError> {
    let val: Value =
        serde_json::from_str(body).map_err(|e| VenueError::Parse(format!("dhan order: {e}")))?;
    let status = val
        .get("orderStatus")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_uppercase();
    if status == "REJECTED" {
        let reason = val
            .get("omsErrorDescription")
            .or_else(|| val.get("errorMessage"))
            .and_then(Value::as_str)
            .unwrap_or("dhan order rejected")
            .to_string();
        return Ok(ExecutionEvent::Rejected {
            client_order_id: client_order_id.to_string(),
            reason,
        });
    }
    let venue_order_id = val
        .get("orderId")
        .and_then(Value::as_str)
        .ok_or_else(|| VenueError::Parse("dhan order missing orderId".to_string()))?
        .to_string();
    Ok(ExecutionEvent::Accepted {
        client_order_id: client_order_id.to_string(),
        venue_order_id,
    })
}

/// Parse a Dhan cancel order JSON response into [`ExecutionEvent`].
pub fn parse_cancel_response(
    body: &str,
    client_order_id: &str,
) -> Result<ExecutionEvent, VenueError> {
    let val: Value =
        serde_json::from_str(body).map_err(|e| VenueError::Parse(format!("dhan cancel: {e}")))?;
    let status = val
        .get("orderStatus")
        .and_then(Value::as_str)
        .map(str::to_ascii_uppercase);
    match status.as_deref() {
        Some("CANCELLED" | "CANCELED") => Ok(ExecutionEvent::Cancelled {
            client_order_id: client_order_id.to_string(),
        }),
        Some("REJECTED") => {
            let reason = val
                .get("omsErrorDescription")
                .or_else(|| val.get("errorMessage"))
                .and_then(Value::as_str)
                .unwrap_or("dhan cancel rejected")
                .to_string();
            Err(VenueError::Rejected {
                venue: "dhan".to_string(),
                reason,
            })
        }
        Some(other) => Err(VenueError::Rejected {
            venue: "dhan".to_string(),
            reason: format!("unexpected cancel orderStatus '{other}'"),
        }),
        None => {
            if let Some(reason) = val
                .get("omsErrorDescription")
                .or_else(|| val.get("errorMessage"))
                .and_then(Value::as_str)
            {
                return Err(VenueError::Rejected {
                    venue: "dhan".to_string(),
                    reason: reason.to_string(),
                });
            }
            Err(VenueError::Parse(
                "dhan cancel missing orderStatus".to_string(),
            ))
        }
    }
}

/// Parse Dhan `GET /v2/positions` response into [`Position`]s.
pub fn parse_positions_response(body: &str) -> Result<Vec<Position>, VenueError> {
    let rows: Vec<Value> = serde_json::from_str(body)
        .map_err(|e| VenueError::Parse(format!("dhan positions: {e}")))?;
    let ts_ns = now_ts_ns();
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let qty = parse_decimal_value(
            row.get("netQty")
                .ok_or_else(|| VenueError::Parse("dhan position missing netQty".to_string()))?,
            "netQty",
        )?;
        if qty.is_zero() {
            continue;
        }
        let exch = row
            .get("exchangeSegment")
            .and_then(Value::as_str)
            .map_or("NSE", |s| if s.starts_with("BSE") { "BSE" } else { "NSE" });
        let sym = row
            .get("tradingSymbol")
            .and_then(Value::as_str)
            .ok_or_else(|| VenueError::Parse("dhan position missing tradingSymbol".to_string()))?;
        let instrument = InstrumentId::try_new(exch, sym)
            .map_err(|e| VenueError::Parse(format!("dhan position symbol: {e}")))?;
        let mut pos = Position::new(instrument, Currency::INR, Decimal::ONE);
        if let Some(avg_val) = row.get("costPrice") {
            let d = parse_decimal_value(avg_val, "costPrice")?;
            if d > Decimal::ZERO {
                let unit_cost = parse_price_value(avg_val, "costPrice")?;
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

/// Parse Dhan `GET /v2/fundlimit` response into INR available balance.
pub fn parse_fundlimit_response(body: &str) -> Result<Vec<Money>, VenueError> {
    let val: Value = serde_json::from_str(body)
        .map_err(|e| VenueError::Parse(format!("dhan fundlimit: {e}")))?;
    let cash_val = val
        .get("availabelBalance")
        .or_else(|| val.get("availableBalance"))
        .ok_or_else(|| VenueError::Parse("dhan fundlimit missing availableBalance".to_string()))?;
    let amount = parse_decimal_value(cash_val, "availableBalance")?;
    Ok(vec![Money::new(amount, Currency::INR)])
}

/// Dhan API v2 execution venue.
pub struct DhanVenue {
    base_url: String,
    creds: DhanCredentials,
    client: Client,
    instruments: InstrumentList,
}

impl fmt::Debug for DhanVenue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DhanVenue")
            .field("base_url", &self.base_url)
            .field("creds", &self.creds)
            .finish()
    }
}

impl DhanVenue {
    /// Construct a Dhan venue targeting [`DEFAULT_BASE_URL`].
    pub fn new(creds: DhanCredentials) -> Result<Self, VenueError> {
        Self::with_base_url(creds, DEFAULT_BASE_URL)
    }

    /// Construct a Dhan venue targeting a custom base URL.
    pub fn with_base_url(
        creds: DhanCredentials,
        base_url: impl Into<String>,
    ) -> Result<Self, VenueError> {
        creds.validate()?;
        let client = build_http_client(DEFAULT_TIMEOUT_SECS)?;
        Ok(Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            creds,
            client,
            instruments: InstrumentList::new(ListBroker::Dhan)?,
        })
    }

    /// Look instrument ids up in `instruments` instead of the broker's published list.
    #[must_use]
    pub fn with_instruments(mut self, instruments: InstrumentList) -> Self {
        self.instruments = instruments;
        self
    }

    fn auth_headers(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        req.header("access-token", self.creds.access_token.expose())
            .header("client-id", self.creds.client_id.expose())
            .header("Accept", "application/json")
    }
}

#[async_trait]
impl ExecutionVenue for DhanVenue {
    fn id(&self) -> &str {
        "dhan"
    }

    async fn submit(&self, intent: &OrderIntent) -> Result<ExecutionEvent, VenueError> {
        let listing = self.instruments.resolve(intent, Utc::now()).await?;
        let payload = build_submit_body(self.creds.client_id.expose(), &listing, intent)?;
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
        let resp = self
            .auth_headers(
                self.client
                    .delete(format!("{}/v2/orders/{client_order_id}", self.base_url)),
            )
            .send()
            .await
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        let body = read_checked_body(self.id(), resp).await?;
        parse_cancel_response(&body, client_order_id)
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
            .auth_headers(self.client.get(format!("{}/v2/fundlimit", self.base_url)))
            .send()
            .await
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        let body = read_checked_body(self.id(), resp).await?;
        parse_fundlimit_response(&body)
    }
}
