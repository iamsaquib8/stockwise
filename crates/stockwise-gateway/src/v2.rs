//! Native StockWise `/api/v2/*` endpoints (exact `Decimal` strings — beyond OpenAlgo).

use crate::audit::NewAuditEntry;
use crate::auth::{AuthIdentity, VerifyOutcome};
use crate::state::{GatewayState, infer_currency, openalgo_to_instrument};
use axum::Json;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeMap;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Instant;
use stockwise_engine::{PortfolioLedger, RiskGate, TestLog};
use stockwise_types::{OrderIntent, OrderType, Price, Qty, Side, TimeInForce};

fn v2_error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({
            "error": {
                "code": code,
                "message": message.into(),
            }
        })),
    )
        .into_response()
}

fn extract_header_key(headers: &HeaderMap) -> String {
    if let Some(val) = headers.get("x-api-key").and_then(|v| v.to_str().ok())
        && !val.trim().is_empty()
    {
        return val.trim().to_string();
    }
    if let Some(val) = headers.get("authorization").and_then(|v| v.to_str().ok())
        && let Some(tok) = val
            .strip_prefix("Bearer ")
            .or_else(|| val.strip_prefix("bearer "))
        && !tok.trim().is_empty()
    {
        return tok.trim().to_string();
    }
    String::new()
}

#[allow(clippy::result_large_err)]
fn auth_v2(
    state: &GatewayState,
    headers: &HeaderMap,
    method: &str,
    endpoint: &str,
    started: Instant,
) -> Result<AuthIdentity, Response> {
    let key = extract_header_key(headers);
    match state.auth.verify(&key) {
        VerifyOutcome::Ok(id) => Ok(id),
        VerifyOutcome::Unauthorized => {
            let _ = state.audit.record(&NewAuditEntry {
                key_name: "anonymous",
                client_ip: "127.0.0.1",
                method,
                endpoint,
                symbol: None,
                mode: state.current_mode().as_str(),
                http_status: 401,
                latency_us: u64::try_from(started.elapsed().as_micros()).unwrap_or(0),
                verdict: "unauthorized",
                detail: Some("missing or invalid API key"),
            });
            Err(v2_error(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "Missing or invalid API key (send X-API-Key or Authorization: Bearer <key>)",
            ))
        }
        VerifyOutcome::RateLimited { key_name } => {
            let _ = state.audit.record(&NewAuditEntry {
                key_name: &key_name,
                client_ip: "127.0.0.1",
                method,
                endpoint,
                symbol: None,
                mode: state.current_mode().as_str(),
                http_status: 429,
                latency_us: u64::try_from(started.elapsed().as_micros()).unwrap_or(0),
                verdict: "rate_limited",
                detail: Some("rate limit exceeded"),
            });
            Err(v2_error(
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limited",
                "Rate limit exceeded for API key",
            ))
        }
    }
}

/// `GET /api/v2/health/latency`
pub async fn health_latency(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
) -> Response {
    let started = Instant::now();
    let id = match auth_v2(&state, &headers, "GET", "/api/v2/health/latency", started) {
        Ok(id) => id,
        Err(r) => return r,
    };
    let summary = state
        .audit
        .latency_summary()
        .unwrap_or(crate::audit::LatencySummary {
            total_requests: 0,
            p50_us: 0,
            p95_us: 0,
            p99_us: 0,
        });
    let uptime_secs = (Utc::now() - state.started_at).num_seconds().max(0);
    let _ = state.audit.record(&NewAuditEntry {
        key_name: &id.key_name,
        client_ip: "127.0.0.1",
        method: "GET",
        endpoint: "/api/v2/health/latency",
        symbol: None,
        mode: state.current_mode().as_str(),
        http_status: 200,
        latency_us: u64::try_from(started.elapsed().as_micros()).unwrap_or(0),
        verdict: "ok",
        detail: None,
    });
    Json(json!({
        "status": "ok",
        "mode": state.current_mode().as_str(),
        "uptime_secs": uptime_secs,
        "loaded_keys": state.auth.key_count(),
        "latency": summary,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct OrderPreviewReq {
    pub symbol: String,
    #[serde(default)]
    pub exchange: String,
    pub side: String,
    /// Exact decimal string (e.g. `"10"`).
    pub quantity: String,
    #[serde(default)]
    pub limit_price: Option<String>,
    #[serde(default)]
    pub product: Option<String>,
}

/// `POST /api/v2/orders/preview` — exact `Decimal` pre-trade charge, breakeven, and `RiskGate` dry-run.
pub async fn order_preview(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Json(req): Json<OrderPreviewReq>,
) -> Response {
    let started = Instant::now();
    let id = match auth_v2(&state, &headers, "POST", "/api/v2/orders/preview", started) {
        Ok(id) => id,
        Err(r) => return r,
    };

    let instrument = match openalgo_to_instrument(&req.exchange, &req.symbol) {
        Ok(i) => i,
        Err(e) => return v2_error(StatusCode::BAD_REQUEST, "invalid_symbol", e),
    };
    let side = match req.side.trim().to_ascii_uppercase().as_str() {
        "BUY" => Side::Buy,
        "SELL" => Side::Sell,
        other => {
            return v2_error(
                StatusCode::BAD_REQUEST,
                "invalid_side",
                format!("expected BUY or SELL, got `{other}`"),
            );
        }
    };
    let qty_dec = match Decimal::from_str(req.quantity.trim()) {
        Ok(q) if q > Decimal::ZERO => q,
        _ => {
            return v2_error(
                StatusCode::BAD_REQUEST,
                "invalid_quantity",
                "quantity must be a positive decimal string",
            );
        }
    };
    let currency = infer_currency(&instrument, Some(&req.exchange));
    let tick = match state.quotes.quote(&instrument).await {
        Ok(t) => t,
        Err(e) => return v2_error(StatusCode::BAD_GATEWAY, "quote_unavailable", e),
    };
    let (order_type, is_market, ref_price) = match req.limit_price.as_deref() {
        Some(raw) if !raw.trim().is_empty() => {
            let p_dec = match Decimal::from_str(raw.trim()) {
                Ok(d) if d > Decimal::ZERO => d,
                _ => {
                    return v2_error(
                        StatusCode::BAD_REQUEST,
                        "invalid_price",
                        "limit_price must be a positive decimal string",
                    );
                }
            };
            let p = Price::try_new(p_dec).expect("positive");
            (OrderType::Limit { price: p }, false, p)
        }
        _ => (OrderType::Market, true, tick.last),
    };

    let cost_model = state.cost_model(&instrument, req.product.as_deref());
    let estimate =
        cost_model.estimate_order(side, ref_price, Qty::new(qty_dec), currency, is_market);

    let intent = OrderIntent::Submit {
        client_order_id: "preview".to_string(),
        instrument: instrument.clone(),
        side,
        qty: Qty::new(qty_dec),
        order_type,
        tif: TimeInForce::Day,
    };

    let (risk_allowed, risk_reason) = {
        let paper = state.paper.lock().expect("paper lock");
        let mut ledger = PortfolioLedger::new();
        for money in paper.cash_balances().unwrap_or_default() {
            let _ = ledger.deposit(money);
        }
        let mut marks = BTreeMap::new();
        marks.insert(instrument.clone(), ref_price);
        let mut gate = RiskGate::new(state.risk);
        match gate.check_order(
            &intent,
            Some(ref_price),
            Decimal::ONE,
            currency,
            &ledger,
            &marks,
            Utc::now().timestamp_nanos_opt().unwrap_or(0),
        ) {
            Ok(()) => (true, None),
            Err(reason) => (false, Some(reason.to_string())),
        }
    };

    let _ = state.audit.record(&NewAuditEntry {
        key_name: &id.key_name,
        client_ip: "127.0.0.1",
        method: "POST",
        endpoint: "/api/v2/orders/preview",
        symbol: Some(&req.symbol),
        mode: state.current_mode().as_str(),
        http_status: 200,
        latency_us: u64::try_from(started.elapsed().as_micros()).unwrap_or(0),
        verdict: if risk_allowed { "ok" } else { "rejected" },
        detail: risk_reason.as_deref(),
    });

    Json(json!({
        "instrument": instrument.to_string(),
        "currency": currency.to_string(),
        "side": if side == Side::Buy { "BUY" } else { "SELL" },
        "quantity": qty_dec.to_string(),
        "reference_price": ref_price.as_decimal().to_string(),
        "notional": (ref_price.as_decimal() * qty_dec).to_string(),
        "charges": estimate.as_ref().map(|e| json!({
            "model": e.model,
            "fill_price": e.fill_price.to_string(),
            "fee": e.fees.to_string(),
            "exit_fee": e.exit_fees.to_string(),
            "fee_currency": e.currency.to_string(),
            "breakeven_price": e.breakeven_price.map(|p| p.to_string()),
        })),
        "risk_gate": {
            "allowed": risk_allowed,
            "reason": risk_reason,
        },
        "mode": state.current_mode().as_str(),
    }))
    .into_response()
}

/// `GET /api/v2/tested` — saved backtest luck-check audit log.
pub async fn tested(State(state): State<Arc<GatewayState>>, headers: HeaderMap) -> Response {
    let started = Instant::now();
    let id = match auth_v2(&state, &headers, "GET", "/api/v2/tested", started) {
        Ok(id) => id,
        Err(r) => return r,
    };

    let entries = state
        .data_dir
        .as_deref()
        .map(|dir| {
            let log = TestLog::beside(&dir.join("paper.db"));
            log.read().map(|s| s.entries).unwrap_or_default()
        })
        .unwrap_or_default();

    let _ = state.audit.record(&NewAuditEntry {
        key_name: &id.key_name,
        client_ip: "127.0.0.1",
        method: "GET",
        endpoint: "/api/v2/tested",
        symbol: None,
        mode: state.current_mode().as_str(),
        http_status: 200,
        latency_us: u64::try_from(started.elapsed().as_micros()).unwrap_or(0),
        verdict: "ok",
        detail: None,
    });
    Json(json!({
        "count": entries.len(),
        "entries": entries,
    }))
    .into_response()
}

/// `GET /api/v2/broker/status` — read-only gateway & broker profile separation view.
pub async fn broker_status(State(state): State<Arc<GatewayState>>, headers: HeaderMap) -> Response {
    let started = Instant::now();
    let id = match auth_v2(&state, &headers, "GET", "/api/v2/broker/status", started) {
        Ok(id) => id,
        Err(r) => return r,
    };
    let effective_profile = headers
        .get("x-stockwise-profile")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| id.broker_profile.clone())
        .or_else(|| state.default_broker_profile.clone());

    let _ = state.audit.record(&NewAuditEntry {
        key_name: &id.key_name,
        client_ip: "127.0.0.1",
        method: "GET",
        endpoint: "/api/v2/broker/status",
        symbol: None,
        mode: state.current_mode().as_str(),
        http_status: 200,
        latency_us: u64::try_from(started.elapsed().as_micros()).unwrap_or(0),
        verdict: "ok",
        detail: None,
    });
    Json(json!({
        "mode": state.current_mode().as_str(),
        "key_name": id.key_name,
        "scope": id.scope,
        "effective_profile": effective_profile,
        "live_execution_enabled": false,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct AuditQuery {
    #[serde(default = "default_audit_limit")]
    pub limit: usize,
}

fn default_audit_limit() -> usize {
    50
}

/// `GET /api/v2/audit` — recent structured gateway audit entries.
pub async fn audit_entries(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Query(q): Query<AuditQuery>,
) -> Response {
    let started = Instant::now();
    let _id = match auth_v2(&state, &headers, "GET", "/api/v2/audit", started) {
        Ok(id) => id,
        Err(r) => return r,
    };
    let entries = state.audit.recent(q.limit).unwrap_or_default();
    Json(json!({
        "count": entries.len(),
        "entries": entries,
    }))
    .into_response()
}

/// `GET /api/v2/ws/status` — live WebSocket multiplexer client, budget, and staleness telemetry.
pub async fn ws_status(State(state): State<Arc<GatewayState>>, headers: HeaderMap) -> Response {
    let started = Instant::now();
    let _id = match auth_v2(&state, &headers, "GET", "/api/v2/ws/status", started) {
        Ok(id) => id,
        Err(r) => return r,
    };
    let now_ns = Utc::now().timestamp_nanos_opt().unwrap_or(0);
    let snap = state.ws.status_snapshot(now_ns);
    Json(snap).into_response()
}
