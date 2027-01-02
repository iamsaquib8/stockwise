//! OpenAlgo `/api/v1/*` drop-in compatibility handlers.
//!
//! All internal accounting stays exact `rust_decimal::Decimal`. Numeric DTO conversion happens
//! strictly at this HTTP edge so unmodified Python `openalgo` SDK clients work out of the box.

use crate::audit::NewAuditEntry;
use crate::auth::{AuthIdentity, VerifyOutcome};
use crate::state::{
    GatewayMode, GatewayState, decimal_to_f64, infer_currency, instrument_to_openalgo,
    openalgo_to_instrument, price_to_f64,
};
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, NaiveDate};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Instant;
use stockwise_types::{ExecutionEvent, OrderIntent, OrderType, Price, Qty, Side, TimeInForce};

/// Standard OpenAlgo `/api/v1` error response envelope.
fn error_response(status: StatusCode, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({
            "status": "error",
            "message": message.into(),
        })),
    )
        .into_response()
}

/// Extract API key from OpenAlgo JSON body `apikey` field or `Authorization: Bearer ...` / `X-API-Key`.
fn extract_apikey(headers: &HeaderMap, body_key: Option<&str>) -> String {
    if let Some(k) = body_key.map(str::trim).filter(|s| !s.is_empty()) {
        return k.to_string();
    }
    if let Some(val) = headers.get("x-api-key").and_then(|v| v.to_str().ok())
        && !val.trim().is_empty()
    {
        return val.trim().to_string();
    }
    if let Some(val) = headers.get("authorization").and_then(|v| v.to_str().ok())
        && let Some(token) = val
            .strip_prefix("Bearer ")
            .or_else(|| val.strip_prefix("bearer "))
        && !token.trim().is_empty()
    {
        return token.trim().to_string();
    }
    String::new()
}

fn client_ip_from_headers(headers: &HeaderMap) -> String {
    headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "127.0.0.1".to_string())
}

#[allow(clippy::too_many_arguments)]
fn log_audit(
    state: &GatewayState,
    key_name: &str,
    client_ip: &str,
    method: &str,
    endpoint: &str,
    symbol: Option<&str>,
    http_status: StatusCode,
    started: Instant,
    verdict: &str,
    detail: Option<&str>,
) {
    let latency_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    let _ = state.audit.record(&NewAuditEntry {
        key_name,
        client_ip,
        method,
        endpoint,
        symbol,
        mode: state.current_mode().as_str(),
        http_status: http_status.as_u16(),
        latency_us,
        verdict,
        detail,
    });
}

#[allow(clippy::too_many_arguments, clippy::result_large_err)]
fn authenticate(
    state: &GatewayState,
    headers: &HeaderMap,
    body_key: Option<&str>,
    require_paper_order: bool,
    method: &str,
    endpoint: &str,
    symbol: Option<&str>,
    started: Instant,
) -> Result<AuthIdentity, Response> {
    let candidate = extract_apikey(headers, body_key);
    let ip = client_ip_from_headers(headers);
    match state.auth.verify(&candidate) {
        VerifyOutcome::Ok(id) => {
            if require_paper_order && !id.scope.allows_paper_order() {
                log_audit(
                    state,
                    &id.key_name,
                    &ip,
                    method,
                    endpoint,
                    symbol,
                    StatusCode::FORBIDDEN,
                    started,
                    "forbidden",
                    Some("key scope does not allow order mutations"),
                );
                return Err(error_response(
                    StatusCode::FORBIDDEN,
                    "API key scope does not allow order mutations; create a `paper` scoped key",
                ));
            }
            Ok(id)
        }
        VerifyOutcome::Unauthorized => {
            log_audit(
                state,
                "anonymous",
                &ip,
                method,
                endpoint,
                symbol,
                StatusCode::UNAUTHORIZED,
                started,
                "unauthorized",
                Some("invalid apikey"),
            );
            Err(error_response(
                StatusCode::UNAUTHORIZED,
                "Invalid openalgo apikey",
            ))
        }
        VerifyOutcome::RateLimited { key_name } => {
            log_audit(
                state,
                &key_name,
                &ip,
                method,
                endpoint,
                symbol,
                StatusCode::TOO_MANY_REQUESTS,
                started,
                "rate_limited",
                Some("rate limit exceeded"),
            );
            Err(error_response(
                StatusCode::TOO_MANY_REQUESTS,
                "Rate limit exceeded for API key",
            ))
        }
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct ApiKeyOnlyReq {
    #[serde(default)]
    pub apikey: Option<String>,
}

/// `POST /api/v1/ping`
pub async fn ping(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Json(req): Json<ApiKeyOnlyReq>,
) -> Response {
    let started = Instant::now();
    let id = match authenticate(
        &state,
        &headers,
        req.apikey.as_deref(),
        false,
        "POST",
        "/api/v1/ping",
        None,
        started,
    ) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let broker = id
        .broker_profile
        .clone()
        .or_else(|| state.default_broker_profile.clone())
        .unwrap_or_else(|| "stockwise_paper".to_string());
    log_audit(
        &state,
        &id.key_name,
        &client_ip_from_headers(&headers),
        "POST",
        "/api/v1/ping",
        None,
        StatusCode::OK,
        started,
        "ok",
        None,
    );
    Json(json!({
        "status": "success",
        "data": {
            "broker": broker,
            "message": "pong",
            "engine": "stockwise",
            "mode": state.current_mode().as_str(),
        }
    }))
    .into_response()
}

/// `POST /api/v1/analyzer` and `GET /api/v1/analyzer/status`
pub async fn analyzer_status(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    body: Option<Json<ApiKeyOnlyReq>>,
) -> Response {
    let started = Instant::now();
    let key = body.as_ref().and_then(|b| b.apikey.as_deref());
    let id = match authenticate(
        &state,
        &headers,
        key,
        false,
        "POST",
        "/api/v1/analyzer/status",
        None,
        started,
    ) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let mode = state.current_mode();
    let total_logs = state
        .audit
        .latency_summary()
        .map(|s| s.total_requests)
        .unwrap_or(0);
    log_audit(
        &state,
        &id.key_name,
        &client_ip_from_headers(&headers),
        "POST",
        "/api/v1/analyzer/status",
        None,
        StatusCode::OK,
        started,
        "ok",
        None,
    );
    Json(json!({
        "status": "success",
        "data": {
            "analyze_mode": mode.is_analyze(),
            "mode": mode.as_str(),
            "total_logs": total_logs,
        }
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct AnalyzerToggleReq {
    #[serde(default)]
    pub apikey: Option<String>,
    /// OpenAlgo sends `mode: true` for analyze, `mode: false` for live.
    #[serde(default)]
    pub mode: Option<bool>,
    /// Optional explicit StockWise non-live mode string (`analyze`, `propose`, `shadow_live`, `sandbox`).
    #[serde(default)]
    pub target_mode: Option<String>,
}

/// `POST /api/v1/analyzer/toggle`
///
/// Safety invariant: attempting to arm real-money live mode (`mode: false` without a non-live
/// `target_mode`, or `target_mode: "live"`) is strictly refused with HTTP 403.
pub async fn analyzer_toggle(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Json(req): Json<AnalyzerToggleReq>,
) -> Response {
    let started = Instant::now();
    let id = match authenticate(
        &state,
        &headers,
        req.apikey.as_deref(),
        true,
        "POST",
        "/api/v1/analyzer/toggle",
        None,
        started,
    ) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let next_mode = if let Some(target) = req.target_mode.as_deref() {
        match GatewayMode::from_str(target) {
            Ok(m) => m,
            Err(e) => {
                log_audit(
                    &state,
                    &id.key_name,
                    &client_ip_from_headers(&headers),
                    "POST",
                    "/api/v1/analyzer/toggle",
                    None,
                    StatusCode::FORBIDDEN,
                    started,
                    "rejected",
                    Some("live mode refused"),
                );
                return error_response(StatusCode::FORBIDDEN, e.to_string());
            }
        }
    } else {
        match req.mode {
            Some(true) => GatewayMode::Analyze,
            Some(false) => {
                log_audit(
                    &state,
                    &id.key_name,
                    &client_ip_from_headers(&headers),
                    "POST",
                    "/api/v1/analyzer/toggle",
                    None,
                    StatusCode::FORBIDDEN,
                    started,
                    "rejected",
                    Some("remote switch to live mode refused"),
                );
                return error_response(
                    StatusCode::FORBIDDEN,
                    "refused: real-money live mode cannot be enabled over /api/v1/analyzer/toggle; \
                     pass target_mode (`analyze`, `propose`, `shadow_live`, or `sandbox`)",
                );
            }
            None => GatewayMode::Analyze,
        }
    };

    *state.mode.write().expect("mode lock") = next_mode;
    state.ws.publish_system(
        crate::ws::SystemChannel::Risk,
        json!({
            "event": "mode_changed",
            "mode": next_mode.as_str(),
            "analyze_mode": next_mode.is_analyze(),
            "by": id.key_name,
        }),
    );
    log_audit(
        &state,
        &id.key_name,
        &client_ip_from_headers(&headers),
        "POST",
        "/api/v1/analyzer/toggle",
        None,
        StatusCode::OK,
        started,
        "ok",
        Some(next_mode.as_str()),
    );
    Json(json!({
        "status": "success",
        "data": {
            "analyze_mode": next_mode.is_analyze(),
            "mode": next_mode.as_str(),
            "message": format!("Gateway mode set to {}", next_mode.as_str()),
        }
    }))
    .into_response()
}

/// `POST /api/v1/funds`
pub async fn funds(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Json(req): Json<ApiKeyOnlyReq>,
) -> Response {
    let started = Instant::now();
    let id = match authenticate(
        &state,
        &headers,
        req.apikey.as_deref(),
        false,
        "POST",
        "/api/v1/funds",
        None,
        started,
    ) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let (cash_total, realized_total, balances_by_currency) = {
        let paper = state.paper.lock().expect("paper lock");
        let balances = paper.cash_balances().unwrap_or_default();
        let positions = paper.positions().unwrap_or_default();
        let primary_cash = balances
            .first()
            .map(|m| decimal_to_f64(m.amount))
            .unwrap_or(0.0);
        let realized = positions
            .iter()
            .map(|p| p.realized_pnl)
            .fold(Decimal::ZERO, |a, b| a + b);
        let map: BTreeMap<String, f64> = balances
            .iter()
            .map(|m| (m.currency.to_string(), decimal_to_f64(m.amount)))
            .collect();
        (primary_cash, decimal_to_f64(realized), map)
    };

    log_audit(
        &state,
        &id.key_name,
        &client_ip_from_headers(&headers),
        "POST",
        "/api/v1/funds",
        None,
        StatusCode::OK,
        started,
        "ok",
        None,
    );
    Json(json!({
        "status": "success",
        "data": {
            "availablecash": cash_total,
            "collateral": 0.0,
            "m2mrealized": realized_total,
            "m2munrealized": 0.0,
            "utiliseddebits": 0.0,
            "currencies": balances_by_currency,
        }
    }))
    .into_response()
}

/// `POST /api/v1/holdings`
pub async fn holdings(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Json(req): Json<ApiKeyOnlyReq>,
) -> Response {
    let started = Instant::now();
    let id = match authenticate(
        &state,
        &headers,
        req.apikey.as_deref(),
        false,
        "POST",
        "/api/v1/holdings",
        None,
        started,
    ) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let rows: Vec<Value> = {
        let paper = state.paper.lock().expect("paper lock");
        paper
            .positions()
            .unwrap_or_default()
            .into_iter()
            .filter(|p| !p.net_qty().is_zero())
            .map(|p| {
                let (exchange, symbol) = instrument_to_openalgo(&p.instrument);
                let qty = p.net_qty();
                let avg = p.avg_unit_cost().unwrap_or(Decimal::ZERO);
                json!({
                    "symbol": symbol,
                    "exchange": exchange,
                    "quantity": decimal_to_f64(qty),
                    "product": "CNC",
                    "average_price": decimal_to_f64(avg),
                    "pnl": decimal_to_f64(p.realized_pnl),
                    "pnlpercent": 0.0,
                })
            })
            .collect()
    };

    log_audit(
        &state,
        &id.key_name,
        &client_ip_from_headers(&headers),
        "POST",
        "/api/v1/holdings",
        None,
        StatusCode::OK,
        started,
        "ok",
        None,
    );
    Json(json!({
        "status": "success",
        "data": {
            "holdings": rows,
            "statistics": {
                "totalholdingvalue": 0.0,
                "totalinvvalue": 0.0,
                "totalprofitandloss": 0.0,
                "totalpnlpercentage": 0.0,
            }
        }
    }))
    .into_response()
}

/// `POST /api/v1/positionbook`
pub async fn positionbook(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Json(req): Json<ApiKeyOnlyReq>,
) -> Response {
    let started = Instant::now();
    let id = match authenticate(
        &state,
        &headers,
        req.apikey.as_deref(),
        false,
        "POST",
        "/api/v1/positionbook",
        None,
        started,
    ) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let positions = {
        let paper = state.paper.lock().expect("paper lock");
        paper.positions().unwrap_or_default()
    };

    let mut rows = Vec::with_capacity(positions.len());
    for p in positions {
        let (exchange, symbol) = instrument_to_openalgo(&p.instrument);
        let qty = p.net_qty();
        let avg = p.avg_unit_cost().unwrap_or(Decimal::ZERO);
        let ltp_price = state.quotes.quote(&p.instrument).await.ok().map(|t| t.last);
        let ltp_f64 = ltp_price
            .map(price_to_f64)
            .unwrap_or_else(|| decimal_to_f64(avg));
        let unreal = ltp_price
            .map(|mark| decimal_to_f64(p.unrealized_pnl(mark)))
            .unwrap_or(0.0);
        rows.push(json!({
            "symbol": symbol,
            "exchange": exchange,
            "product": "CNC",
            "quantity": decimal_to_f64(qty),
            "average_price": decimal_to_f64(avg),
            "ltp": ltp_f64,
            "pnl": unreal + decimal_to_f64(p.realized_pnl),
        }));
    }

    log_audit(
        &state,
        &id.key_name,
        &client_ip_from_headers(&headers),
        "POST",
        "/api/v1/positionbook",
        None,
        StatusCode::OK,
        started,
        "ok",
        None,
    );
    Json(json!({
        "status": "success",
        "data": rows,
    }))
    .into_response()
}

/// `POST /api/v1/orderbook`
pub async fn orderbook(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Json(req): Json<ApiKeyOnlyReq>,
) -> Response {
    let started = Instant::now();
    let id = match authenticate(
        &state,
        &headers,
        req.apikey.as_deref(),
        false,
        "POST",
        "/api/v1/orderbook",
        None,
        started,
    ) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let (orders, open_count, complete_count) = {
        let paper = state.paper.lock().expect("paper lock");
        let open = paper.open_orders().unwrap_or_default();
        let fills = paper.recent_fills(100).unwrap_or_default();
        let mut out = Vec::with_capacity(open.len() + fills.len());
        for o in &open {
            let (exchange, symbol) = instrument_to_openalgo(&o.instrument);
            let price = match o.order_type {
                OrderType::Limit { price } => price_to_f64(price),
                OrderType::StopLimit { limit, .. } => price_to_f64(limit),
                _ => 0.0,
            };
            let trigger = match o.order_type {
                OrderType::Stop { trigger } | OrderType::StopLimit { trigger, .. } => {
                    price_to_f64(trigger)
                }
                _ => 0.0,
            };
            out.push(json!({
                "orderid": o.client_order_id,
                "symbol": symbol,
                "exchange": exchange,
                "action": if o.side == Side::Buy { "BUY" } else { "SELL" },
                "quantity": decimal_to_f64(o.qty.as_decimal()),
                "price": price,
                "trigger_price": trigger,
                "pricetype": order_type_label(o.order_type),
                "product": "CNC",
                "order_status": "open",
            }));
        }
        for f in &fills {
            let (exchange, symbol) = instrument_to_openalgo(&f.instrument);
            out.push(json!({
                "orderid": f.client_order_id,
                "symbol": symbol,
                "exchange": exchange,
                "action": if f.side == Side::Buy { "BUY" } else { "SELL" },
                "quantity": decimal_to_f64(f.fill_qty.as_decimal()),
                "price": price_to_f64(f.fill_price),
                "trigger_price": 0.0,
                "pricetype": "MARKET",
                "product": "CNC",
                "order_status": "complete",
            }));
        }
        (out, open.len(), fills.len())
    };

    log_audit(
        &state,
        &id.key_name,
        &client_ip_from_headers(&headers),
        "POST",
        "/api/v1/orderbook",
        None,
        StatusCode::OK,
        started,
        "ok",
        None,
    );
    Json(json!({
        "status": "success",
        "data": {
            "orders": orders,
            "statistics": {
                "total_open_orders": open_count,
                "total_completed_orders": complete_count,
                "total_rejected_orders": 0,
            }
        }
    }))
    .into_response()
}

/// `POST /api/v1/tradebook`
pub async fn tradebook(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Json(req): Json<ApiKeyOnlyReq>,
) -> Response {
    let started = Instant::now();
    let id = match authenticate(
        &state,
        &headers,
        req.apikey.as_deref(),
        false,
        "POST",
        "/api/v1/tradebook",
        None,
        started,
    ) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let trades: Vec<Value> = {
        let paper = state.paper.lock().expect("paper lock");
        paper
            .recent_fills(200)
            .unwrap_or_default()
            .into_iter()
            .map(|f| {
                let (exchange, symbol) = instrument_to_openalgo(&f.instrument);
                let ts = DateTime::from_timestamp_nanos(f.ts_ns).to_rfc3339();
                json!({
                    "orderid": f.client_order_id,
                    "symbol": symbol,
                    "exchange": exchange,
                    "action": if f.side == Side::Buy { "BUY" } else { "SELL" },
                    "quantity": decimal_to_f64(f.fill_qty.as_decimal()),
                    "average_price": price_to_f64(f.fill_price),
                    "trade_value": decimal_to_f64(f.fill_price.as_decimal() * f.fill_qty.as_decimal()),
                    "fee": decimal_to_f64(f.fee.amount),
                    "product": "CNC",
                    "timestamp": ts,
                })
            })
            .collect()
    };

    log_audit(
        &state,
        &id.key_name,
        &client_ip_from_headers(&headers),
        "POST",
        "/api/v1/tradebook",
        None,
        StatusCode::OK,
        started,
        "ok",
        None,
    );
    Json(json!({
        "status": "success",
        "data": trades,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct QuoteReq {
    #[serde(default)]
    pub apikey: Option<String>,
    pub symbol: String,
    #[serde(default)]
    pub exchange: String,
}

/// `POST /api/v1/quotes`
pub async fn quotes(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Json(req): Json<QuoteReq>,
) -> Response {
    let started = Instant::now();
    let id = match authenticate(
        &state,
        &headers,
        req.apikey.as_deref(),
        false,
        "POST",
        "/api/v1/quotes",
        Some(&req.symbol),
        started,
    ) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let instrument = match openalgo_to_instrument(&req.exchange, &req.symbol) {
        Ok(i) => i,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, e),
    };
    match state.quotes.quote(&instrument).await {
        Ok(tick) => {
            log_audit(
                &state,
                &id.key_name,
                &client_ip_from_headers(&headers),
                "POST",
                "/api/v1/quotes",
                Some(&req.symbol),
                StatusCode::OK,
                started,
                "ok",
                None,
            );
            let ltp = price_to_f64(tick.last);
            Json(json!({
                "status": "success",
                "data": {
                    "ltp": ltp,
                    "bid": tick.bid.map(price_to_f64).unwrap_or(ltp),
                    "ask": tick.ask.map(price_to_f64).unwrap_or(ltp),
                    "open": ltp,
                    "high": ltp,
                    "low": ltp,
                    "prev_close": ltp,
                    "volume": decimal_to_f64(tick.size.as_decimal()),
                    "oi": 0,
                    "ts_ns": tick.ts_ns,
                }
            }))
            .into_response()
        }
        Err(e) => {
            log_audit(
                &state,
                &id.key_name,
                &client_ip_from_headers(&headers),
                "POST",
                "/api/v1/quotes",
                Some(&req.symbol),
                StatusCode::BAD_GATEWAY,
                started,
                "error",
                Some(&e),
            );
            error_response(StatusCode::BAD_GATEWAY, e)
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct MultiQuoteItem {
    pub symbol: String,
    #[serde(default)]
    pub exchange: String,
}

#[derive(Debug, Deserialize)]
pub struct MultiQuotesReq {
    #[serde(default)]
    pub apikey: Option<String>,
    pub symbols: Vec<MultiQuoteItem>,
}

/// `POST /api/v1/multiquotes`
pub async fn multiquotes(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Json(req): Json<MultiQuotesReq>,
) -> Response {
    let started = Instant::now();
    let id = match authenticate(
        &state,
        &headers,
        req.apikey.as_deref(),
        false,
        "POST",
        "/api/v1/multiquotes",
        None,
        started,
    ) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let mut results = Vec::with_capacity(req.symbols.len());
    for item in &req.symbols {
        match openalgo_to_instrument(&item.exchange, &item.symbol) {
            Ok(inst) => match state.quotes.quote(&inst).await {
                Ok(tick) => {
                    let ltp = price_to_f64(tick.last);
                    results.push(json!({
                        "symbol": item.symbol,
                        "exchange": item.exchange,
                        "status": "success",
                        "data": {
                            "ltp": ltp,
                            "bid": tick.bid.map(price_to_f64).unwrap_or(ltp),
                            "ask": tick.ask.map(price_to_f64).unwrap_or(ltp),
                            "volume": decimal_to_f64(tick.size.as_decimal()),
                            "ts_ns": tick.ts_ns,
                        }
                    }));
                }
                Err(err) => results.push(json!({
                    "symbol": item.symbol,
                    "exchange": item.exchange,
                    "status": "error",
                    "error": err,
                })),
            },
            Err(err) => results.push(json!({
                "symbol": item.symbol,
                "exchange": item.exchange,
                "status": "error",
                "error": err,
            })),
        }
    }

    log_audit(
        &state,
        &id.key_name,
        &client_ip_from_headers(&headers),
        "POST",
        "/api/v1/multiquotes",
        None,
        StatusCode::OK,
        started,
        "ok",
        None,
    );
    Json(json!({
        "status": "success",
        "results": results,
    }))
    .into_response()
}

/// `POST /api/v1/depth`
pub async fn depth(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Json(req): Json<QuoteReq>,
) -> Response {
    let started = Instant::now();
    let id = match authenticate(
        &state,
        &headers,
        req.apikey.as_deref(),
        false,
        "POST",
        "/api/v1/depth",
        Some(&req.symbol),
        started,
    ) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let instrument = match openalgo_to_instrument(&req.exchange, &req.symbol) {
        Ok(i) => i,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, e),
    };
    match state.quotes.depth(&instrument).await {
        Ok(book) => {
            let bids: Vec<Value> = book
                .bids
                .iter()
                .map(|l| {
                    json!({
                        "price": price_to_f64(l.price),
                        "quantity": decimal_to_f64(l.qty.as_decimal()),
                    })
                })
                .collect();
            let asks: Vec<Value> = book
                .asks
                .iter()
                .map(|l| {
                    json!({
                        "price": price_to_f64(l.price),
                        "quantity": decimal_to_f64(l.qty.as_decimal()),
                    })
                })
                .collect();
            log_audit(
                &state,
                &id.key_name,
                &client_ip_from_headers(&headers),
                "POST",
                "/api/v1/depth",
                Some(&req.symbol),
                StatusCode::OK,
                started,
                "ok",
                None,
            );
            Json(json!({
                "status": "success",
                "data": {
                    "bids": bids,
                    "asks": asks,
                    "ts_ns": book.ts_ns,
                }
            }))
            .into_response()
        }
        Err(e) => error_response(StatusCode::BAD_GATEWAY, e),
    }
}

#[derive(Debug, Deserialize)]
pub struct HistoryReq {
    #[serde(default)]
    pub apikey: Option<String>,
    pub symbol: String,
    #[serde(default)]
    pub exchange: String,
    #[serde(default = "default_interval")]
    pub interval: String,
    #[serde(default)]
    pub start_date: Option<String>,
    #[serde(default)]
    pub end_date: Option<String>,
}

fn default_interval() -> String {
    "D".to_string()
}

/// `POST /api/v1/history`
pub async fn history(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Json(req): Json<HistoryReq>,
) -> Response {
    let started = Instant::now();
    let id = match authenticate(
        &state,
        &headers,
        req.apikey.as_deref(),
        false,
        "POST",
        "/api/v1/history",
        Some(&req.symbol),
        started,
    ) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let instrument = match openalgo_to_instrument(&req.exchange, &req.symbol) {
        Ok(i) => i,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, e),
    };
    let start_ts = req
        .start_date
        .as_deref()
        .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .and_then(|dt| dt.and_utc().timestamp_nanos_opt())
        .unwrap_or(0);
    let end_ts = req
        .end_date
        .as_deref()
        .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
        .and_then(|d| d.and_hms_opt(23, 59, 59))
        .and_then(|dt| dt.and_utc().timestamp_nanos_opt())
        .unwrap_or(i64::MAX);

    match state
        .quotes
        .history(&instrument, &req.interval, start_ts, end_ts)
        .await
    {
        Ok(bars) => {
            let rows: Vec<Value> = bars
                .into_iter()
                .map(|b| {
                    json!({
                        "timestamp": b.open_ts_ns / 1_000_000_000,
                        "open": price_to_f64(b.open),
                        "high": price_to_f64(b.high),
                        "low": price_to_f64(b.low),
                        "close": price_to_f64(b.close),
                        "volume": decimal_to_f64(b.volume),
                    })
                })
                .collect();
            log_audit(
                &state,
                &id.key_name,
                &client_ip_from_headers(&headers),
                "POST",
                "/api/v1/history",
                Some(&req.symbol),
                StatusCode::OK,
                started,
                "ok",
                None,
            );
            Json(json!({
                "status": "success",
                "data": rows,
            }))
            .into_response()
        }
        Err(e) => error_response(StatusCode::BAD_GATEWAY, e),
    }
}

/// `POST /api/v1/intervals`
pub async fn intervals(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Json(req): Json<ApiKeyOnlyReq>,
) -> Response {
    let started = Instant::now();
    let id = match authenticate(
        &state,
        &headers,
        req.apikey.as_deref(),
        false,
        "POST",
        "/api/v1/intervals",
        None,
        started,
    ) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    log_audit(
        &state,
        &id.key_name,
        &client_ip_from_headers(&headers),
        "POST",
        "/api/v1/intervals",
        None,
        StatusCode::OK,
        started,
        "ok",
        None,
    );
    Json(json!({
        "status": "success",
        "data": {
            "minutes": ["1m", "5m", "15m", "30m"],
            "hours": ["1h"],
            "days": ["D"],
            "weeks": ["W"],
        }
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct SearchReq {
    #[serde(default)]
    pub apikey: Option<String>,
    #[serde(default)]
    pub query: String,
    #[serde(default)]
    pub symbol: Option<String>,
    #[serde(default)]
    pub exchange: Option<String>,
}

/// `POST /api/v1/symbol`
pub async fn symbol_info(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Json(req): Json<SearchReq>,
) -> Response {
    let started = Instant::now();
    let target = req.symbol.as_deref().unwrap_or(&req.query);
    let id = match authenticate(
        &state,
        &headers,
        req.apikey.as_deref(),
        false,
        "POST",
        "/api/v1/symbol",
        Some(target),
        started,
    ) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let found = state.quotes.search(target, req.exchange.as_deref()).await;
    log_audit(
        &state,
        &id.key_name,
        &client_ip_from_headers(&headers),
        "POST",
        "/api/v1/symbol",
        Some(target),
        StatusCode::OK,
        started,
        "ok",
        None,
    );
    match found.into_iter().next() {
        Some(info) => Json(json!({ "status": "success", "data": info })).into_response(),
        None => error_response(
            StatusCode::NOT_FOUND,
            format!("symbol `{target}` not found"),
        ),
    }
}

/// `POST /api/v1/search`
pub async fn search(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Json(req): Json<SearchReq>,
) -> Response {
    let started = Instant::now();
    let id = match authenticate(
        &state,
        &headers,
        req.apikey.as_deref(),
        false,
        "POST",
        "/api/v1/search",
        Some(&req.query),
        started,
    ) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let found = state
        .quotes
        .search(&req.query, req.exchange.as_deref())
        .await;
    log_audit(
        &state,
        &id.key_name,
        &client_ip_from_headers(&headers),
        "POST",
        "/api/v1/search",
        Some(&req.query),
        StatusCode::OK,
        started,
        "ok",
        None,
    );
    Json(json!({
        "status": "success",
        "data": found,
    }))
    .into_response()
}

/// Deserialize a JSON number or numeric string cleanly into a [`Decimal`].
fn parse_decimal_field(v: &Value, field: &str) -> Result<Decimal, String> {
    match v {
        Value::String(s) => {
            Decimal::from_str(s.trim()).map_err(|_| format!("invalid decimal for `{field}`: `{s}`"))
        }
        Value::Number(n) => Decimal::from_str(&n.to_string())
            .map_err(|_| format!("invalid number for `{field}`: `{n}`")),
        _ => Err(format!("expected number or string for `{field}`")),
    }
}

fn parse_optional_decimal(v: &Option<Value>, field: &str) -> Result<Option<Decimal>, String> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(other) => parse_decimal_field(other, field).map(Some),
    }
}

fn parse_side(action: &str) -> Result<Side, String> {
    match action.trim().to_ascii_uppercase().as_str() {
        "BUY" => Ok(Side::Buy),
        "SELL" => Ok(Side::Sell),
        other => Err(format!("invalid action `{other}`: expected BUY or SELL")),
    }
}

fn parse_order_type(
    pricetype: &str,
    price: Option<Decimal>,
    trigger_price: Option<Decimal>,
) -> Result<OrderType, String> {
    match pricetype.trim().to_ascii_uppercase().as_str() {
        "MARKET" | "" => Ok(OrderType::Market),
        "LIMIT" => {
            let px = price.ok_or_else(|| "LIMIT order requires `price` > 0".to_string())?;
            let p = Price::try_new(px).map_err(|e| e.to_string())?;
            Ok(OrderType::Limit { price: p })
        }
        "SL-M" | "STOP" => {
            let tr = trigger_price
                .ok_or_else(|| "SL-M order requires `trigger_price` > 0".to_string())?;
            let t = Price::try_new(tr).map_err(|e| e.to_string())?;
            Ok(OrderType::Stop { trigger: t })
        }
        "SL" | "STOP_LIMIT" => {
            let px = price.ok_or_else(|| "SL order requires `price` > 0".to_string())?;
            let tr =
                trigger_price.ok_or_else(|| "SL order requires `trigger_price` > 0".to_string())?;
            let limit = Price::try_new(px).map_err(|e| e.to_string())?;
            let trigger = Price::try_new(tr).map_err(|e| e.to_string())?;
            Ok(OrderType::StopLimit { trigger, limit })
        }
        other => Err(format!(
            "unsupported pricetype `{other}`: expected MARKET, LIMIT, SL, or SL-M"
        )),
    }
}

fn order_type_label(ot: OrderType) -> &'static str {
    match ot {
        OrderType::Market => "MARKET",
        OrderType::Limit { .. } => "LIMIT",
        OrderType::Stop { .. } => "SL-M",
        OrderType::StopLimit { .. } => "SL",
    }
}

#[derive(Debug, Deserialize)]
pub struct PlaceOrderReq {
    #[serde(default)]
    pub apikey: Option<String>,
    #[serde(default)]
    pub strategy: Option<String>,
    pub symbol: String,
    #[serde(default)]
    pub exchange: String,
    pub action: String,
    pub quantity: Value,
    #[serde(default)]
    pub pricetype: String,
    #[serde(default)]
    pub product: Option<String>,
    #[serde(default)]
    pub price: Option<Value>,
    #[serde(default)]
    pub trigger_price: Option<Value>,
}

#[allow(clippy::too_many_arguments)]
async fn execute_single_paper_order(
    state: &GatewayState,
    symbol: &str,
    exchange: &str,
    side: Side,
    qty_dec: Decimal,
    order_type: OrderType,
    product: Option<&str>,
    tag: &str,
) -> Result<(String, ExecutionEvent), (StatusCode, String)> {
    if qty_dec <= Decimal::ZERO {
        return Err((
            StatusCode::BAD_REQUEST,
            "quantity must be strictly positive".to_string(),
        ));
    }
    let instrument =
        openalgo_to_instrument(exchange, symbol).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    // Refuse execution when a streamed instrument's WebSocket feed has gone silent/stale.
    let now_ns = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
    if let Err(msg) = state
        .ws
        .staleness
        .lock()
        .expect("staleness lock")
        .ensure_fresh_for_execution(&instrument, now_ns)
    {
        state.ws.publish_system(
            crate::ws::SystemChannel::Risk,
            json!({
                "event": "stale_order_refused",
                "instrument": instrument.to_string(),
                "reason": msg,
            }),
        );
        return Err((StatusCode::SERVICE_UNAVAILABLE, msg));
    }
    let currency = infer_currency(&instrument, Some(exchange));
    let tick = state
        .quotes
        .quote(&instrument)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, e))?;
    let held_instruments: Vec<_> = {
        let paper = state.paper.lock().expect("paper lock");
        paper
            .positions()
            .unwrap_or_default()
            .into_iter()
            .filter(|p| !p.net_qty().is_zero() && p.currency == currency)
            .map(|p| p.instrument)
            .collect()
    };
    let mut marks = BTreeMap::new();
    marks.insert(instrument.clone(), tick.last);
    for held in held_instruments {
        if held != instrument
            && let Ok(t) = state.quotes.quote(&held).await
        {
            marks.insert(held, t.last);
        }
    }

    let client_order_id = state.next_order_id(tag);
    let intent = OrderIntent::Submit {
        client_order_id: client_order_id.clone(),
        instrument: instrument.clone(),
        side,
        qty: Qty::new(qty_dec),
        order_type,
        tif: TimeInForce::Day,
    };
    let cost_model = state.cost_model(&instrument, product);
    let mut paper = state.paper.lock().expect("paper lock");
    let _ = paper.begin_currency(currency);
    let event = paper
        .execute_order_with_marks(
            &intent,
            tick.last,
            currency,
            &cost_model,
            &state.risk,
            &marks,
        )
        .map_err(|e| (StatusCode::UNPROCESSABLE_ENTITY, e.to_string()))?;
    let (ex_label, sym_label) = instrument_to_openalgo(&instrument);
    let status_label = match &event {
        ExecutionEvent::Rejected { .. } => "rejected",
        ExecutionEvent::Cancelled { .. } => "cancelled",
        ExecutionEvent::Filled { .. } => "complete",
        _ => "open",
    };
    state.ws.publish_system(
        crate::ws::SystemChannel::OrderUpdate,
        json!({
            "orderid": client_order_id,
            "symbol": sym_label,
            "exchange": ex_label,
            "action": if side == Side::Buy { "BUY" } else { "SELL" },
            "quantity": decimal_to_f64(qty_dec),
            "order_status": status_label,
            "mode": state.current_mode().as_str(),
        }),
    );
    Ok((client_order_id, event))
}

/// `POST /api/v1/placeorder`
pub async fn placeorder(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Json(req): Json<PlaceOrderReq>,
) -> Response {
    let started = Instant::now();
    let id = match authenticate(
        &state,
        &headers,
        req.apikey.as_deref(),
        true,
        "POST",
        "/api/v1/placeorder",
        Some(&req.symbol),
        started,
    ) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let side = match parse_side(&req.action) {
        Ok(s) => s,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, e),
    };
    let qty_dec = match parse_decimal_field(&req.quantity, "quantity") {
        Ok(q) => q,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, e),
    };
    let price = match parse_optional_decimal(&req.price, "price") {
        Ok(p) => p,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, e),
    };
    let trigger = match parse_optional_decimal(&req.trigger_price, "trigger_price") {
        Ok(t) => t,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, e),
    };
    let order_type = match parse_order_type(&req.pricetype, price, trigger) {
        Ok(ot) => ot,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, e),
    };

    match execute_single_paper_order(
        &state,
        &req.symbol,
        &req.exchange,
        side,
        qty_dec,
        order_type,
        req.product.as_deref(),
        "ord",
    )
    .await
    {
        Ok((order_id, ExecutionEvent::Rejected { reason, .. })) => {
            log_audit(
                &state,
                &id.key_name,
                &client_ip_from_headers(&headers),
                "POST",
                "/api/v1/placeorder",
                Some(&req.symbol),
                StatusCode::UNPROCESSABLE_ENTITY,
                started,
                "rejected",
                Some(&reason),
            );
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({
                    "status": "error",
                    "orderid": order_id,
                    "message": reason,
                })),
            )
                .into_response()
        }
        Ok((order_id, _event)) => {
            log_audit(
                &state,
                &id.key_name,
                &client_ip_from_headers(&headers),
                "POST",
                "/api/v1/placeorder",
                Some(&req.symbol),
                StatusCode::OK,
                started,
                "ok",
                req.strategy.as_deref(),
            );
            Json(json!({
                "status": "success",
                "orderid": order_id,
                "mode": state.current_mode().as_str(),
            }))
            .into_response()
        }
        Err((status, msg)) => {
            log_audit(
                &state,
                &id.key_name,
                &client_ip_from_headers(&headers),
                "POST",
                "/api/v1/placeorder",
                Some(&req.symbol),
                status,
                started,
                "error",
                Some(&msg),
            );
            error_response(status, msg)
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct SmartOrderReq {
    #[serde(default)]
    pub apikey: Option<String>,
    #[serde(default)]
    pub strategy: Option<String>,
    pub symbol: String,
    #[serde(default)]
    pub exchange: String,
    pub action: String,
    pub quantity: Value,
    pub position_size: Value,
    #[serde(default)]
    pub pricetype: String,
    #[serde(default)]
    pub product: Option<String>,
    #[serde(default)]
    pub price: Option<Value>,
    #[serde(default)]
    pub trigger_price: Option<Value>,
}

/// `POST /api/v1/placesmartorder` — computes exact delta between target `position_size` and current net position.
pub async fn placesmartorder(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Json(req): Json<SmartOrderReq>,
) -> Response {
    let started = Instant::now();
    let id = match authenticate(
        &state,
        &headers,
        req.apikey.as_deref(),
        true,
        "POST",
        "/api/v1/placesmartorder",
        Some(&req.symbol),
        started,
    ) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let instrument = match openalgo_to_instrument(&req.exchange, &req.symbol) {
        Ok(i) => i,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, e),
    };
    let target_pos = match parse_decimal_field(&req.position_size, "position_size") {
        Ok(p) => p,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, e),
    };
    let current_pos = {
        let paper = state.paper.lock().expect("paper lock");
        paper
            .positions()
            .unwrap_or_default()
            .into_iter()
            .find(|p| p.instrument == instrument)
            .map(|p| p.net_qty())
            .unwrap_or(Decimal::ZERO)
    };

    let delta = target_pos - current_pos;
    if delta.is_zero() {
        log_audit(
            &state,
            &id.key_name,
            &client_ip_from_headers(&headers),
            "POST",
            "/api/v1/placesmartorder",
            Some(&req.symbol),
            StatusCode::OK,
            started,
            "ok",
            Some("no-op: already at target position_size"),
        );
        return Json(json!({
            "status": "success",
            "message": "No order needed; position already matches target position_size",
            "orderid": Value::Null,
        }))
        .into_response();
    }

    let side = if delta > Decimal::ZERO {
        Side::Buy
    } else {
        Side::Sell
    };
    let qty_dec = delta.abs();
    let price = match parse_optional_decimal(&req.price, "price") {
        Ok(p) => p,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, e),
    };
    let trigger = match parse_optional_decimal(&req.trigger_price, "trigger_price") {
        Ok(t) => t,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, e),
    };
    let order_type = match parse_order_type(&req.pricetype, price, trigger) {
        Ok(ot) => ot,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, e),
    };

    match execute_single_paper_order(
        &state,
        &req.symbol,
        &req.exchange,
        side,
        qty_dec,
        order_type,
        req.product.as_deref(),
        "smart",
    )
    .await
    {
        Ok((_order_id, ExecutionEvent::Rejected { reason, .. })) => {
            log_audit(
                &state,
                &id.key_name,
                &client_ip_from_headers(&headers),
                "POST",
                "/api/v1/placesmartorder",
                Some(&req.symbol),
                StatusCode::UNPROCESSABLE_ENTITY,
                started,
                "rejected",
                Some(&reason),
            );
            error_response(StatusCode::UNPROCESSABLE_ENTITY, reason)
        }
        Ok((order_id, _)) => {
            log_audit(
                &state,
                &id.key_name,
                &client_ip_from_headers(&headers),
                "POST",
                "/api/v1/placesmartorder",
                Some(&req.symbol),
                StatusCode::OK,
                started,
                "ok",
                req.strategy.as_deref(),
            );
            Json(json!({
                "status": "success",
                "orderid": order_id,
                "computed_action": if side == Side::Buy { "BUY" } else { "SELL" },
                "computed_quantity": decimal_to_f64(qty_dec),
            }))
            .into_response()
        }
        Err((status, msg)) => error_response(status, msg),
    }
}

#[derive(Debug, Deserialize)]
pub struct SplitOrderReq {
    #[serde(default)]
    pub apikey: Option<String>,
    pub symbol: String,
    #[serde(default)]
    pub exchange: String,
    pub action: String,
    pub quantity: Value,
    pub splitsize: Value,
    #[serde(default)]
    pub pricetype: String,
    #[serde(default)]
    pub product: Option<String>,
    #[serde(default)]
    pub price: Option<Value>,
    #[serde(default)]
    pub trigger_price: Option<Value>,
}

/// `POST /api/v1/splitorder` — splits a large order into `splitsize` slices.
pub async fn splitorder(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Json(req): Json<SplitOrderReq>,
) -> Response {
    let started = Instant::now();
    let id = match authenticate(
        &state,
        &headers,
        req.apikey.as_deref(),
        true,
        "POST",
        "/api/v1/splitorder",
        Some(&req.symbol),
        started,
    ) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let side = match parse_side(&req.action) {
        Ok(s) => s,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, e),
    };
    let total_qty = match parse_decimal_field(&req.quantity, "quantity") {
        Ok(q) if q > Decimal::ZERO => q,
        Ok(_) => return error_response(StatusCode::BAD_REQUEST, "quantity must be > 0"),
        Err(e) => return error_response(StatusCode::BAD_REQUEST, e),
    };
    let split_size = match parse_decimal_field(&req.splitsize, "splitsize") {
        Ok(s) if s > Decimal::ZERO => s,
        Ok(_) => return error_response(StatusCode::BAD_REQUEST, "splitsize must be > 0"),
        Err(e) => return error_response(StatusCode::BAD_REQUEST, e),
    };
    let price = match parse_optional_decimal(&req.price, "price") {
        Ok(p) => p,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, e),
    };
    let trigger = match parse_optional_decimal(&req.trigger_price, "trigger_price") {
        Ok(t) => t,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, e),
    };
    let order_type = match parse_order_type(&req.pricetype, price, trigger) {
        Ok(ot) => ot,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, e),
    };

    let mut remaining = total_qty;
    let mut results = Vec::new();
    let mut slice_num = 0_u32;
    while remaining > Decimal::ZERO && slice_num < 100 {
        slice_num += 1;
        let qty = remaining.min(split_size);
        remaining -= qty;
        match execute_single_paper_order(
            &state,
            &req.symbol,
            &req.exchange,
            side,
            qty,
            order_type,
            req.product.as_deref(),
            "split",
        )
        .await
        {
            Ok((order_id, ExecutionEvent::Rejected { reason, .. })) => {
                results.push(json!({
                    "order_num": slice_num,
                    "quantity": decimal_to_f64(qty),
                    "status": "error",
                    "orderid": order_id,
                    "message": reason,
                }));
            }
            Ok((order_id, _)) => {
                results.push(json!({
                    "order_num": slice_num,
                    "quantity": decimal_to_f64(qty),
                    "status": "success",
                    "orderid": order_id,
                }));
            }
            Err((_, msg)) => {
                results.push(json!({
                    "order_num": slice_num,
                    "quantity": decimal_to_f64(qty),
                    "status": "error",
                    "message": msg,
                }));
            }
        }
    }

    log_audit(
        &state,
        &id.key_name,
        &client_ip_from_headers(&headers),
        "POST",
        "/api/v1/splitorder",
        Some(&req.symbol),
        StatusCode::OK,
        started,
        "ok",
        None,
    );
    Json(json!({
        "status": "success",
        "split_size": decimal_to_f64(split_size),
        "total_quantity": decimal_to_f64(total_qty),
        "results": results,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct BasketOrderItem {
    pub symbol: String,
    #[serde(default)]
    pub exchange: String,
    pub action: String,
    pub quantity: Value,
    #[serde(default)]
    pub pricetype: String,
    #[serde(default)]
    pub product: Option<String>,
    #[serde(default)]
    pub price: Option<Value>,
    #[serde(default)]
    pub trigger_price: Option<Value>,
}

#[derive(Debug, Deserialize)]
pub struct BasketOrderReq {
    #[serde(default)]
    pub apikey: Option<String>,
    pub orders: Vec<BasketOrderItem>,
}

/// `POST /api/v1/basketorder`
pub async fn basketorder(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Json(req): Json<BasketOrderReq>,
) -> Response {
    let started = Instant::now();
    let id = match authenticate(
        &state,
        &headers,
        req.apikey.as_deref(),
        true,
        "POST",
        "/api/v1/basketorder",
        None,
        started,
    ) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let mut results = Vec::with_capacity(req.orders.len());
    for item in &req.orders {
        let res: Result<(String, ExecutionEvent), (StatusCode, String)> = async {
            let side = parse_side(&item.action).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
            let qty = parse_decimal_field(&item.quantity, "quantity")
                .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
            let price = parse_optional_decimal(&item.price, "price")
                .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
            let trigger = parse_optional_decimal(&item.trigger_price, "trigger_price")
                .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
            let ot = parse_order_type(&item.pricetype, price, trigger)
                .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
            execute_single_paper_order(
                &state,
                &item.symbol,
                &item.exchange,
                side,
                qty,
                ot,
                item.product.as_deref(),
                "basket",
            )
            .await
        }
        .await;

        match res {
            Ok((order_id, ExecutionEvent::Rejected { reason, .. })) => results.push(json!({
                "symbol": item.symbol,
                "status": "error",
                "orderid": order_id,
                "message": reason,
            })),
            Ok((order_id, _)) => results.push(json!({
                "symbol": item.symbol,
                "status": "success",
                "orderid": order_id,
            })),
            Err((_, msg)) => results.push(json!({
                "symbol": item.symbol,
                "status": "error",
                "message": msg,
            })),
        }
    }

    log_audit(
        &state,
        &id.key_name,
        &client_ip_from_headers(&headers),
        "POST",
        "/api/v1/basketorder",
        None,
        StatusCode::OK,
        started,
        "ok",
        None,
    );
    Json(json!({
        "status": "success",
        "results": results,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct CancelOrderReq {
    #[serde(default)]
    pub apikey: Option<String>,
    pub orderid: String,
}

/// `POST /api/v1/cancelorder`
pub async fn cancelorder(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Json(req): Json<CancelOrderReq>,
) -> Response {
    let started = Instant::now();
    let id = match authenticate(
        &state,
        &headers,
        req.apikey.as_deref(),
        true,
        "POST",
        "/api/v1/cancelorder",
        None,
        started,
    ) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let result = {
        let mut paper = state.paper.lock().expect("paper lock");
        paper.cancel_order(&req.orderid)
    };
    match result {
        Ok(ExecutionEvent::Cancelled { client_order_id }) => {
            log_audit(
                &state,
                &id.key_name,
                &client_ip_from_headers(&headers),
                "POST",
                "/api/v1/cancelorder",
                None,
                StatusCode::OK,
                started,
                "ok",
                None,
            );
            Json(json!({
                "status": "success",
                "orderid": client_order_id,
            }))
            .into_response()
        }
        Ok(ExecutionEvent::Rejected { reason, .. }) => {
            error_response(StatusCode::UNPROCESSABLE_ENTITY, reason)
        }
        Ok(_) => Json(json!({ "status": "success", "orderid": req.orderid })).into_response(),
        Err(e) => error_response(StatusCode::NOT_FOUND, e.to_string()),
    }
}

/// `POST /api/v1/cancelallorder`
pub async fn cancelallorder(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Json(req): Json<ApiKeyOnlyReq>,
) -> Response {
    let started = Instant::now();
    let id = match authenticate(
        &state,
        &headers,
        req.apikey.as_deref(),
        true,
        "POST",
        "/api/v1/cancelallorder",
        None,
        started,
    ) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let (canceled, failed) = {
        let mut paper = state.paper.lock().expect("paper lock");
        let open = paper.open_orders().unwrap_or_default();
        let mut ok_ids = Vec::new();
        let mut err_ids = Vec::new();
        for o in open {
            match paper.cancel_order(&o.client_order_id) {
                Ok(ExecutionEvent::Cancelled { client_order_id }) => ok_ids.push(client_order_id),
                _ => err_ids.push(o.client_order_id),
            }
        }
        (ok_ids, err_ids)
    };

    log_audit(
        &state,
        &id.key_name,
        &client_ip_from_headers(&headers),
        "POST",
        "/api/v1/cancelallorder",
        None,
        StatusCode::OK,
        started,
        "ok",
        None,
    );
    Json(json!({
        "status": "success",
        "canceled_orders": canceled,
        "failed_cancellations": failed,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct ModifyOrderReq {
    #[serde(default)]
    pub apikey: Option<String>,
    pub orderid: String,
    pub symbol: String,
    #[serde(default)]
    pub exchange: String,
    pub action: String,
    pub quantity: Value,
    #[serde(default)]
    pub pricetype: String,
    #[serde(default)]
    pub product: Option<String>,
    #[serde(default)]
    pub price: Option<Value>,
    #[serde(default)]
    pub trigger_price: Option<Value>,
}

/// `POST /api/v1/modifyorder` — cancels existing open order and submits replacement.
pub async fn modifyorder(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Json(req): Json<ModifyOrderReq>,
) -> Response {
    let started = Instant::now();
    let id = match authenticate(
        &state,
        &headers,
        req.apikey.as_deref(),
        true,
        "POST",
        "/api/v1/modifyorder",
        Some(&req.symbol),
        started,
    ) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    {
        let mut paper = state.paper.lock().expect("paper lock");
        if let Err(e) = paper.cancel_order(&req.orderid) {
            return error_response(StatusCode::NOT_FOUND, e.to_string());
        }
    }
    let side = match parse_side(&req.action) {
        Ok(s) => s,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, e),
    };
    let qty = match parse_decimal_field(&req.quantity, "quantity") {
        Ok(q) => q,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, e),
    };
    let price = match parse_optional_decimal(&req.price, "price") {
        Ok(p) => p,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, e),
    };
    let trigger = match parse_optional_decimal(&req.trigger_price, "trigger_price") {
        Ok(t) => t,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, e),
    };
    let ot = match parse_order_type(&req.pricetype, price, trigger) {
        Ok(ot) => ot,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, e),
    };

    match execute_single_paper_order(
        &state,
        &req.symbol,
        &req.exchange,
        side,
        qty,
        ot,
        req.product.as_deref(),
        "mod",
    )
    .await
    {
        Ok((new_id, _)) => {
            log_audit(
                &state,
                &id.key_name,
                &client_ip_from_headers(&headers),
                "POST",
                "/api/v1/modifyorder",
                Some(&req.symbol),
                StatusCode::OK,
                started,
                "ok",
                None,
            );
            Json(json!({
                "status": "success",
                "orderid": new_id,
                "replaced_orderid": req.orderid,
            }))
            .into_response()
        }
        Err((status, msg)) => error_response(status, msg),
    }
}

/// `POST /api/v1/closeposition` — flattens all open paper positions with market exit orders.
pub async fn closeposition(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Json(req): Json<ApiKeyOnlyReq>,
) -> Response {
    let started = Instant::now();
    let id = match authenticate(
        &state,
        &headers,
        req.apikey.as_deref(),
        true,
        "POST",
        "/api/v1/closeposition",
        None,
        started,
    ) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let open_positions = {
        let paper = state.paper.lock().expect("paper lock");
        paper
            .positions()
            .unwrap_or_default()
            .into_iter()
            .filter(|p| !p.net_qty().is_zero())
            .collect::<Vec<_>>()
    };

    let mut closed = Vec::new();
    for pos in open_positions {
        let qty = pos.net_qty();
        let side = if qty > Decimal::ZERO {
            Side::Sell
        } else {
            Side::Buy
        };
        let (exchange, symbol) = instrument_to_openalgo(&pos.instrument);
        if let Ok((order_id, _)) = execute_single_paper_order(
            &state,
            &symbol,
            &exchange,
            side,
            qty.abs(),
            OrderType::Market,
            None,
            "close",
        )
        .await
        {
            closed.push(json!({
                "symbol": symbol,
                "exchange": exchange,
                "orderid": order_id,
                "quantity": decimal_to_f64(qty.abs()),
            }));
        }
    }

    log_audit(
        &state,
        &id.key_name,
        &client_ip_from_headers(&headers),
        "POST",
        "/api/v1/closeposition",
        None,
        StatusCode::OK,
        started,
        "ok",
        None,
    );
    Json(json!({
        "status": "success",
        "message": format!("Closed {} open position(s)", closed.len()),
        "closed": closed,
    }))
    .into_response()
}
