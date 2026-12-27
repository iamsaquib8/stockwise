//! Alpaca REST connector, for the practice account only (Alpaca calls it paper trading).
//!
//! [`PAPER_BASE_URL`] is the only address in here, and no setting, argument or answer changes it.
//! There is on purpose no way to reach an account with real money.

use crate::brokers::alpaca_account::{self, AccountState, MAX_ORDERS};
use crate::http::{
    DEFAULT_TIMEOUT_SECS, build_order_client, map_reqwest_error, now_ts_ns, parse_decimal_value,
    parse_price_value, read_checked_body, truncate_snippet,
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

/// Address of Alpaca's practice accounts.
pub const PAPER_BASE_URL: &str = "https://paper-api.alpaca.markets";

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
        // Alpaca starts the key ids of real-money accounts with AK and those of practice ones with PK.
        if self.api_key.expose().trim().starts_with("AK") {
            return Err(VenueError::Unsupported(
                "this is the key of an Alpaca account with real money. StockWise only uses an Alpaca practice account; save the keys of that one"
                    .to_string(),
            ));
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

/// Refuse an answer that does not repeat every term of the order in `sent`.
fn answers_this_order(body: &str, sent: &Value) -> Result<(), VenueError> {
    let answer: Value =
        serde_json::from_str(body).map_err(|e| VenueError::Parse(format!("alpaca order: {e}")))?;
    let words = ["client_order_id", "symbol", "side", "type", "time_in_force"];
    let numbers = ["qty", "limit_price", "stop_price"];
    // Left out is the same as null, and what cannot be read equals nothing.
    let number = |order: &Value, key: &str| match &order[key] {
        Value::Null => Some(None),
        value => parse_decimal_value(value, key).ok().map(Some),
    };
    let same = |key: &&str| {
        if numbers.contains(key) {
            number(&answer, key).is_some_and(|n| Some(n) == number(sent, key))
        } else {
            answer[*key].is_string() && answer[*key] == sent[*key]
        }
    };
    let terms = words.iter().chain(&numbers);
    let other: Vec<&str> = terms.copied().filter(|key| !same(key)).collect();
    if other.is_empty() {
        return Ok(());
    }
    Err(VenueError::Parse(format!(
        "alpaca has an order that differs from the one it was sent, in {}",
        other.join(", ")
    )))
}

/// Whether a refusal may only say that this order is there already. How Alpaca words that is not
/// known, so anything like it counts.
fn may_be_a_repeat(answer: &str) -> bool {
    let answer = answer.to_lowercase();
    ["client", "unique", "duplicate", "already", "exist"]
        .iter()
        .any(|word| answer.contains(word))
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
        let side = row
            .get("side")
            .and_then(Value::as_str)
            .filter(|side| matches!(*side, "long" | "short"))
            .ok_or_else(|| VenueError::Parse("alpaca position missing side".to_string()))?;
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

/// An Alpaca practice account.
pub struct AlpacaVenue {
    /// Always [`PAPER_BASE_URL`], except in the tests of this file.
    base_url: String,
    creds: AlpacaCredentials,
    client: Client,
}

impl fmt::Debug for AlpacaVenue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AlpacaVenue")
            .field("base_url", &self.base_url)
            .field("creds", &self.creds)
            .finish()
    }
}

impl AlpacaVenue {
    /// The practice account that `creds` belong to.
    pub fn new(creds: AlpacaCredentials) -> Result<Self, VenueError> {
        creds.validate()?;
        Ok(Self {
            base_url: PAPER_BASE_URL.to_string(),
            creds,
            client: build_order_client(DEFAULT_TIMEOUT_SECS)?,
        })
    }

    /// Address that every request goes to.
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    async fn get(&self, path: &str) -> Result<String, VenueError> {
        let request = self.client.get(format!("{}{path}", self.base_url));
        let answer = self.auth_headers(request).send().await;
        let answer = answer.map_err(|e| map_reqwest_error(self.id(), e))?;
        read_checked_body(self.id(), answer).await
    }

    /// Everything the risk limits need. The orders and the cash are read before and after the holdings,
    /// and must be the same: an order that fills in between would be missing or counted twice.
    pub async fn account(&self) -> Result<AccountState, VenueError> {
        let orders = format!("/v2/orders?status=open&nested=false&limit={MAX_ORDERS}");
        for _ in 0..3 {
            let before = alpaca_account::parse_open_orders(&self.get(&orders).await?)?;
            let earlier = alpaca_account::parse_money(&self.get("/v2/account").await?)?;
            let holdings = alpaca_account::parse_holdings(&self.get("/v2/positions").await?)?;
            let money = alpaca_account::parse_money(&self.get("/v2/account").await?)?;
            let open_orders = alpaca_account::parse_open_orders(&self.get(&orders).await?)?;
            if before == open_orders && earlier.cash == money.cash {
                return Ok(AccountState {
                    holdings,
                    open_orders,
                    ..money
                });
            }
        }
        Err(VenueError::Disconnected(
            "the Alpaca practice account kept changing while it was read; try again".into(),
        ))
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

    /// [`VenueError::Rejected`] means that Alpaca refused the order. After any other error nobody
    /// knows whether it has it.
    async fn submit(&self, intent: &OrderIntent) -> Result<ExecutionEvent, VenueError> {
        let payload = build_submit_body(intent)?;
        let resp = self
            .auth_headers(self.client.post(format!("{}/v2/orders", self.base_url)))
            .json(&payload)
            .send()
            .await
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        let status = resp.status();
        let body = resp.text().await;
        let body = body.map_err(|e| map_reqwest_error(self.id(), e))?;
        if !status.is_success() {
            let status = status.as_u16();
            let why = format!("HTTP {status} {}", truncate_snippet(&body, 200));
            // The only refusals of an order in Alpaca's definition.
            return Err(if matches!(status, 403 | 422) && !may_be_a_repeat(&body) {
                VenueError::Rejected {
                    venue: self.id().to_string(),
                    reason: why,
                }
            } else {
                VenueError::Http(format!("alpaca: {why}"))
            });
        }
        answers_this_order(&body, &payload)?;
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

#[cfg(test)]
#[path = "alpaca_tests.rs"]
mod tests;
