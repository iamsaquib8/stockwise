//! Local HTTP gateway for StockWise with OpenAlgo `/api/v1` drop-in compatibility,
//! native exact-`Decimal` `/api/v2` endpoints, OS-keyring scoped API keys, and SQLite audit logging.

pub mod audit;
pub mod auth;
pub mod lock;
pub mod openalgo_v1;
pub mod state;
pub mod v2;
pub mod ws;
pub mod ws_server;

pub use audit::{AuditEntry, AuditError, AuditLog, LatencySummary, NewAuditEntry};
pub use auth::{
    ApiKeyRecord, ApiKeyScope, ApiKeySummary, AuthError, AuthIdentity, AuthManager, CreatedKey,
    GATEWAY_KEYS_ACCOUNT, IpCidr, KEY_PREFIX, VerifyOutcome, create_key, list_keys, load_records,
    resolve_client_ip, revoke_key,
};
pub use lock::{GatewayLock, GatewayLockInfo, LOCK_FILE_NAME, LockError, active_gateway};
pub use state::{
    GatewayMode, GatewayModeError, GatewayState, QuoteProvider, StaticQuoteProvider, SymbolInfo,
    infer_currency, instrument_to_openalgo, openalgo_to_instrument,
};
pub use ws::{
    DEFAULT_MAX_WS_SYMBOLS, DEFAULT_STALE_AFTER_NS, EventHub, StalenessTracker, StreamMode,
    SubDecision, SubPriority, SubscriptionManager, SystemChannel, TickRecorder, UpstreamCommand,
    WsEvent, WsStatusSnapshot, reconnect_backoff,
};
pub use ws_server::{run_upstream_ws_bridge, serve_ws};

use axum::Router;
use axum::routing::{get, post};
use std::sync::Arc;
use tokio::net::TcpListener;

/// Build the complete StockWise gateway `axum::Router` (`/api/v1/*` + `/api/v2/*`).
pub fn build_router(state: Arc<GatewayState>) -> Router {
    Router::new()
        // OpenAlgo /api/v1 drop-in compatibility layer
        .route("/api/v1/ping", post(openalgo_v1::ping))
        .route("/api/v1/analyzer", post(openalgo_v1::analyzer_status))
        .route(
            "/api/v1/analyzer/status",
            get(openalgo_v1::analyzer_status).post(openalgo_v1::analyzer_status),
        )
        .route(
            "/api/v1/analyzer/toggle",
            post(openalgo_v1::analyzer_toggle),
        )
        .route("/api/v1/funds", post(openalgo_v1::funds))
        .route("/api/v1/holdings", post(openalgo_v1::holdings))
        .route("/api/v1/positionbook", post(openalgo_v1::positionbook))
        .route("/api/v1/orderbook", post(openalgo_v1::orderbook))
        .route("/api/v1/tradebook", post(openalgo_v1::tradebook))
        .route("/api/v1/quotes", post(openalgo_v1::quotes))
        .route("/api/v1/multiquotes", post(openalgo_v1::multiquotes))
        .route("/api/v1/depth", post(openalgo_v1::depth))
        .route("/api/v1/history", post(openalgo_v1::history))
        .route("/api/v1/intervals", post(openalgo_v1::intervals))
        .route("/api/v1/symbol", post(openalgo_v1::symbol_info))
        .route("/api/v1/search", post(openalgo_v1::search))
        .route("/api/v1/placeorder", post(openalgo_v1::placeorder))
        .route(
            "/api/v1/placesmartorder",
            post(openalgo_v1::placesmartorder),
        )
        .route("/api/v1/splitorder", post(openalgo_v1::splitorder))
        .route("/api/v1/basketorder", post(openalgo_v1::basketorder))
        .route("/api/v1/modifyorder", post(openalgo_v1::modifyorder))
        .route("/api/v1/cancelorder", post(openalgo_v1::cancelorder))
        .route("/api/v1/cancelallorder", post(openalgo_v1::cancelallorder))
        .route("/api/v1/closeposition", post(openalgo_v1::closeposition))
        // Native StockWise /api/v2 exact-Decimal extensions
        .route("/api/v2/health/latency", get(v2::health_latency))
        .route("/api/v2/orders/preview", post(v2::order_preview))
        .route("/api/v2/tested", get(v2::tested))
        .route("/api/v2/broker/status", get(v2::broker_status))
        .route("/api/v2/audit", get(v2::audit_entries))
        .route("/api/v2/ws/status", get(v2::ws_status))
        .with_state(state)
}

/// Serve the gateway on `listener` until shutdown.
pub async fn serve(listener: TcpListener, state: Arc<GatewayState>) -> std::io::Result<()> {
    let app = build_router(state);
    axum::serve(listener, app).await
}
