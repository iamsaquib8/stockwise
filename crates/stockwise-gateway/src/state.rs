//! Shared gateway runtime state, `GatewayMode` state machine, quote provider trait,
//! and OpenAlgo ↔ StockWise symbol translation helpers.

use crate::audit::AuditLog;
use crate::auth::AuthManager;
use crate::ws::EventHub;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, Mutex, RwLock};
use stockwise_engine::{CostModel, PaperBackplane, PriceList};
use stockwise_types::{Bar, Currency, InstrumentId, OrderBookL2, Price, RiskLimits, Tick};
use thiserror::Error;

/// Active execution mode of the StockWise local gateway.
///
/// Safety invariant: Real-money `Live` mode is NOT a variant reachable from HTTP, Web UI, or MCP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatewayMode {
    /// Default safe mode: all orders route to StockWise's local `PaperBackplane` behind `RiskGate`.
    #[default]
    Analyze,
    /// Stages order intents into the local human-approval queue without auto-filling.
    Propose,
    /// Paper fills paired with live spread/slippage telemetry (Phase 5).
    ShadowLive,
    /// Verified practice/sandbox broker only (Alpaca Paper / Dhan Sandbox).
    Sandbox,
}

impl GatewayMode {
    /// Short lowercase label used in JSON, audit logs, and `gateway.lock`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Analyze => "analyze",
            Self::Propose => "propose",
            Self::ShadowLive => "shadow_live",
            Self::Sandbox => "sandbox",
        }
    }

    /// Whether OpenAlgo's boolean `analyze_mode` flag is true.
    #[must_use]
    pub const fn is_analyze(self) -> bool {
        matches!(self, Self::Analyze | Self::Propose | Self::ShadowLive)
    }
}

impl FromStr for GatewayMode {
    type Err = GatewayModeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "analyze" | "paper" => Ok(Self::Analyze),
            "propose" => Ok(Self::Propose),
            "shadow_live" | "shadow-live" | "shadow" => Ok(Self::ShadowLive),
            "sandbox" => Ok(Self::Sandbox),
            "live" => Err(GatewayModeError::LiveRefused),
            other => Err(GatewayModeError::Unknown(other.to_string())),
        }
    }
}

/// Errors parsing or switching `GatewayMode`.
#[derive(Debug, Error)]
pub enum GatewayModeError {
    /// Real-money live mode cannot be selected via gateway HTTP/CLI flags until #515.
    #[error(
        "real-money live mode is refused: StockWise gateway runs in analyze/paper mode by default \
         and never arms live execution over HTTP, UI, or MCP"
    )]
    LiveRefused,
    /// Unrecognized mode string.
    #[error(
        "unknown gateway mode `{0}`: expected `analyze`, `propose`, `shadow_live`, or `sandbox`"
    )]
    Unknown(String),
}

/// Quote and market-data provider consumed by gateway `/api/v1` and `/api/v2` handlers.
///
/// Offline tests supply [`StaticQuoteProvider`]; production `stockwise serve` supplies a
/// provider backed by StockWise's quote router and `.swv` vault.
#[async_trait]
pub trait QuoteProvider: Send + Sync {
    /// Fetch a latest L1 tick for `instrument`.
    async fn quote(&self, instrument: &InstrumentId) -> Result<Tick, String>;

    /// Fetch an L2 order book for `instrument`, if supported.
    async fn depth(&self, _instrument: &InstrumentId) -> Result<OrderBookL2, String> {
        Err("order book depth is not available from the active quote source".to_string())
    }

    /// Fetch historical bars for `instrument` over `[start_ts_ns, end_ts_ns]`.
    async fn history(
        &self,
        _instrument: &InstrumentId,
        _interval: &str,
        _start_ts_ns: i64,
        _end_ts_ns: i64,
    ) -> Result<Vec<Bar>, String> {
        Ok(Vec::new())
    }

    /// Search known symbols matching `query`.
    async fn search(&self, _query: &str, _exchange: Option<&str>) -> Vec<SymbolInfo> {
        Vec::new()
    }
}

/// Metadata returned by `/api/v1/symbol` and `/api/v1/search`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SymbolInfo {
    pub symbol: String,
    pub exchange: String,
    pub name: String,
    pub instrument_type: String,
    pub lot_size: i64,
    pub tick_size: String,
    pub freeze_qty: i64,
}

/// Deterministic in-memory quote/depth/history provider for offline unit & integration tests.
#[derive(Debug, Default)]
pub struct StaticQuoteProvider {
    ticks: RwLock<BTreeMap<InstrumentId, Tick>>,
    books: RwLock<BTreeMap<InstrumentId, OrderBookL2>>,
    bars: RwLock<BTreeMap<InstrumentId, Vec<Bar>>>,
    symbols: RwLock<Vec<SymbolInfo>>,
}

impl StaticQuoteProvider {
    /// Create an empty static provider.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert or replace a tick for `tick.instrument`.
    pub fn set_tick(&self, tick: Tick) {
        self.ticks
            .write()
            .expect("ticks lock")
            .insert(tick.instrument.clone(), tick);
    }

    /// Insert or replace an L2 book.
    pub fn set_book(&self, book: OrderBookL2) {
        self.books
            .write()
            .expect("books lock")
            .insert(book.instrument.clone(), book);
    }

    /// Insert historical bars for `instrument`.
    pub fn set_bars(&self, instrument: InstrumentId, bars: Vec<Bar>) {
        self.bars
            .write()
            .expect("bars lock")
            .insert(instrument, bars);
    }

    /// Register searchable symbol metadata.
    pub fn add_symbol(&self, info: SymbolInfo) {
        self.symbols.write().expect("symbols lock").push(info);
    }
}

#[async_trait]
impl QuoteProvider for StaticQuoteProvider {
    async fn quote(&self, instrument: &InstrumentId) -> Result<Tick, String> {
        self.ticks
            .read()
            .expect("ticks lock")
            .get(instrument)
            .cloned()
            .ok_or_else(|| format!("no quote available for {instrument}"))
    }

    async fn depth(&self, instrument: &InstrumentId) -> Result<OrderBookL2, String> {
        self.books
            .read()
            .expect("books lock")
            .get(instrument)
            .cloned()
            .ok_or_else(|| format!("no depth available for {instrument}"))
    }

    async fn history(
        &self,
        instrument: &InstrumentId,
        _interval: &str,
        start_ts_ns: i64,
        end_ts_ns: i64,
    ) -> Result<Vec<Bar>, String> {
        let all = self
            .bars
            .read()
            .expect("bars lock")
            .get(instrument)
            .cloned()
            .unwrap_or_default();
        Ok(all
            .into_iter()
            .filter(|b| b.open_ts_ns >= start_ts_ns && b.close_ts_ns <= end_ts_ns)
            .collect())
    }

    async fn search(&self, query: &str, exchange: Option<&str>) -> Vec<SymbolInfo> {
        let q = query.trim().to_ascii_uppercase();
        let ex = exchange.map(|e| e.trim().to_ascii_uppercase());
        self.symbols
            .read()
            .expect("symbols lock")
            .iter()
            .filter(|s| {
                (q.is_empty()
                    || s.symbol.to_ascii_uppercase().contains(&q)
                    || s.name.to_ascii_uppercase().contains(&q))
                    && ex
                        .as_deref()
                        .is_none_or(|e| s.exchange.eq_ignore_ascii_case(e))
            })
            .cloned()
            .collect()
    }
}

/// Shared state held inside `axum::Router`.
pub struct GatewayState {
    pub started_at: DateTime<Utc>,
    pub mode: RwLock<GatewayMode>,
    pub paper: Mutex<PaperBackplane>,
    pub risk: RiskLimits,
    pub price_list: PriceList,
    pub quotes: Arc<dyn QuoteProvider>,
    pub audit: Arc<AuditLog>,
    pub auth: Arc<AuthManager>,
    pub ws: Arc<EventHub>,
    pub default_broker_profile: Option<String>,
    pub data_dir: Option<PathBuf>,
    /// Counter for deterministic unique client order ids within a gateway session.
    order_seq: Mutex<u64>,
}

impl GatewayState {
    /// Construct a new `GatewayState` using the default WebSocket [`EventHub`].
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        mode: GatewayMode,
        paper: PaperBackplane,
        risk: RiskLimits,
        price_list: PriceList,
        quotes: Arc<dyn QuoteProvider>,
        audit: Arc<AuditLog>,
        auth: Arc<AuthManager>,
        default_broker_profile: Option<String>,
        data_dir: Option<PathBuf>,
    ) -> Arc<Self> {
        Self::new_with_ws(
            mode,
            paper,
            risk,
            price_list,
            quotes,
            audit,
            auth,
            EventHub::default_hub(),
            default_broker_profile,
            data_dir,
        )
    }

    /// Construct a new `GatewayState` with an explicit WebSocket [`EventHub`].
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_ws(
        mode: GatewayMode,
        paper: PaperBackplane,
        risk: RiskLimits,
        price_list: PriceList,
        quotes: Arc<dyn QuoteProvider>,
        audit: Arc<AuditLog>,
        auth: Arc<AuthManager>,
        ws: Arc<EventHub>,
        default_broker_profile: Option<String>,
        data_dir: Option<PathBuf>,
    ) -> Arc<Self> {
        Arc::new(Self {
            started_at: Utc::now(),
            mode: RwLock::new(mode),
            paper: Mutex::new(paper),
            risk,
            price_list,
            quotes,
            audit,
            auth,
            ws,
            default_broker_profile,
            data_dir,
            order_seq: Mutex::new(0),
        })
    }

    /// Current gateway mode.
    #[must_use]
    pub fn current_mode(&self) -> GatewayMode {
        *self.mode.read().expect("mode lock")
    }

    /// Generate a unique order ID prefixed with `sw-gw-`.
    pub fn next_order_id(&self, tag: &str) -> String {
        let mut seq = self.order_seq.lock().expect("order_seq lock");
        *seq = seq.saturating_add(1);
        let ts = Utc::now().timestamp_millis();
        format!("sw-gw-{tag}-{ts}-{:04}", *seq)
    }

    /// Resolve cost model for `instrument` and optional OpenAlgo product (`MIS` => intraday).
    #[must_use]
    pub fn cost_model(&self, instrument: &InstrumentId, product: Option<&str>) -> CostModel {
        let intraday = product.is_some_and(|p| p.eq_ignore_ascii_case("MIS"));
        self.price_list
            .for_order(instrument, intraday)
            .unwrap_or_else(|| self.price_list.for_instrument(instrument))
    }
}

/// Convert an OpenAlgo `(exchange, symbol)` pair into a canonical StockWise [`InstrumentId`].
pub fn openalgo_to_instrument(exchange: &str, symbol: &str) -> Result<InstrumentId, String> {
    let ex = exchange.trim().to_ascii_uppercase();
    let sym = symbol.trim();
    if sym.is_empty() {
        return Err("symbol must not be empty".to_string());
    }
    if sym.contains(':') {
        return InstrumentId::from_str(sym).map_err(|e| e.to_string());
    }
    let raw = match ex.as_str() {
        "NSE" => format!("NSE:{sym}"),
        "BSE" => format!("BSE:{sym}"),
        "NASDAQ" | "NYSE" | "US" | "" => sym.to_string(),
        other => format!("{other}:{sym}"),
    };
    InstrumentId::from_str(&raw).map_err(|e| e.to_string())
}

/// Infer settlement currency for `instrument` and optional OpenAlgo `exchange`.
#[must_use]
pub fn infer_currency(instrument: &InstrumentId, exchange: Option<&str>) -> Currency {
    if let Some(ex) = exchange {
        let u = ex.trim().to_ascii_uppercase();
        if matches!(
            u.as_str(),
            "NSE" | "BSE" | "NFO" | "BFO" | "MCX" | "CDS" | "BCD" | "NSE_INDEX" | "BSE_INDEX"
        ) {
            return Currency::INR;
        }
    }
    let sym = instrument.symbol().to_ascii_uppercase();
    if sym.ends_with(".NS") || sym.ends_with(".BO") {
        Currency::INR
    } else if sym.ends_with(".L") {
        Currency::GBP
    } else if sym.ends_with("-EUR") {
        Currency::EUR
    } else {
        Currency::USD
    }
}

/// Convert an OpenAlgo `(symbol, exchange)` view back from a canonical [`InstrumentId`].
#[must_use]
pub fn instrument_to_openalgo(instrument: &InstrumentId) -> (String, String) {
    let sym = instrument.symbol();
    if let Some(base) = sym.strip_suffix(".NS") {
        return ("NSE".to_string(), base.to_string());
    }
    if let Some(base) = sym.strip_suffix(".BO") {
        return ("BSE".to_string(), base.to_string());
    }
    let venue = instrument.venue().to_ascii_uppercase();
    if venue == "AUTO" {
        ("US".to_string(), sym.to_string())
    } else {
        (venue, sym.to_string())
    }
}

/// Convert a [`Decimal`] to `f64` strictly at the OpenAlgo `/api/v1` JSON DTO edge.
#[must_use]
pub fn decimal_to_f64(d: Decimal) -> f64 {
    d.to_f64().unwrap_or(0.0)
}

/// Convert a [`Price`] to `f64` strictly at the OpenAlgo `/api/v1` JSON DTO edge.
#[must_use]
pub fn price_to_f64(p: Price) -> f64 {
    decimal_to_f64(p.as_decimal())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_mode_is_always_refused_by_parser() {
        assert!(matches!(
            GatewayMode::from_str("live"),
            Err(GatewayModeError::LiveRefused)
        ));
        assert_eq!(
            GatewayMode::from_str("analyze").unwrap(),
            GatewayMode::Analyze
        );
        assert_eq!(
            GatewayMode::from_str("propose").unwrap(),
            GatewayMode::Propose
        );
        assert_eq!(
            GatewayMode::from_str("sandbox").unwrap(),
            GatewayMode::Sandbox
        );
    }

    #[test]
    fn openalgo_symbol_round_trip() {
        let id = openalgo_to_instrument("NSE", "RELIANCE").unwrap();
        assert_eq!(infer_currency(&id, Some("NSE")), Currency::INR);
        let (ex, sym) = instrument_to_openalgo(&id);
        assert_eq!(ex, "NSE");
        assert_eq!(sym, "RELIANCE");

        let us = openalgo_to_instrument("US", "AAPL").unwrap();
        assert_eq!(infer_currency(&us, Some("US")), Currency::USD);
    }
}
