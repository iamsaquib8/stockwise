//! `stockwise serve`: local HTTP gateway with OpenAlgo `/api/v1` compatibility,
//! native `/api/v2` exact-Decimal endpoints, scoped OS-keyring API keys, and `gateway.lock`.

use super::config::WorkspaceConfig;
use super::error::{bail_invalid, bail_rejected};
use super::{OutputFormat, account};
use anyhow::{Context, Result};
use async_trait::async_trait;
use clap::Subcommand;
use serde_json::json;
use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::Arc;
use stockwise_engine::PaperBackplane;
use stockwise_gateway::{
    ApiKeyScope, AuditLog, AuthManager, EventHub, GatewayLock, GatewayMode, GatewayState, IpCidr,
    QuoteProvider, SymbolInfo, active_gateway, create_key, list_keys, revoke_key, serve, serve_ws,
};
use stockwise_types::{Bar, InstrumentId, OrderBookL2, Tick, folders};
use stockwise_venues::{KeylessRouter, MarketFeed, OsKeyring, SecretBackend};
use tokio::net::TcpListener;

/// Subcommands under `stockwise serve`.
#[derive(Debug, Clone, Subcommand)]
pub enum ServeCommand {
    /// Manage scoped gateway API keys stored in the OS keyring.
    Key {
        /// Key management action.
        #[command(subcommand)]
        action: ServeKeyCommand,
    },
    /// Show whether a local gateway is running in this data folder.
    Status,
}

/// Subcommands under `stockwise serve key`.
#[derive(Debug, Clone, Subcommand)]
pub enum ServeKeyCommand {
    /// Create a new scoped API key (printed once; only its SHA-256 hash is stored).
    Create {
        /// Unique key name (e.g. `tv-bot`, `python-local`).
        name: String,
        /// Permission scope: `read`, `paper`, or `webhook`.
        #[arg(long, default_value = "paper")]
        scope: String,
        /// Optional default broker profile bound to this key.
        #[arg(long)]
        profile: Option<String>,
        /// Maximum requests per second allowed for this key.
        #[arg(long, default_value_t = 20)]
        rate_limit: u32,
    },
    /// List configured API keys (names, scopes, rate limits; never prints secrets).
    List,
    /// Revoke a gateway API key by name.
    Revoke {
        /// Key name to revoke.
        name: String,
    },
}

/// Production quote provider backed by StockWise's keyless/configured quote router.
struct RouterQuoteProvider;

#[async_trait]
impl QuoteProvider for RouterQuoteProvider {
    async fn quote(&self, instrument: &InstrumentId) -> Result<Tick, String> {
        let router = KeylessRouter::new().map_err(|e| format!("quote router init failed: {e}"))?;
        router
            .fetch_quote(instrument)
            .await
            .map_err(|e| format!("quote lookup failed for {instrument}: {e}"))
    }

    async fn depth(&self, instrument: &InstrumentId) -> Result<OrderBookL2, String> {
        let router = KeylessRouter::new().map_err(|e| format!("quote router init failed: {e}"))?;
        router
            .fetch_book(instrument, 5)
            .await
            .map_err(|e| format!("order book unavailable for {instrument}: {e}"))
    }

    async fn history(
        &self,
        _instrument: &InstrumentId,
        _interval: &str,
        _start_ts_ns: i64,
        _end_ts_ns: i64,
    ) -> Result<Vec<Bar>, String> {
        Ok(Vec::new())
    }

    async fn search(&self, _query: &str, _exchange: Option<&str>) -> Vec<SymbolInfo> {
        Vec::new()
    }
}

/// Handle `stockwise serve key ...` and `stockwise serve status` without starting a server.
pub(super) fn run_subcommand(action: &ServeCommand, format: OutputFormat) -> Result<()> {
    match action {
        ServeCommand::Status => run_status(format),
        ServeCommand::Key { action } => run_key(action, &OsKeyring, format),
    }
}

fn run_status(format: OutputFormat) -> Result<()> {
    let data_dir = folders::data_dir();
    let active = active_gateway(&data_dir);
    if format == OutputFormat::Json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "running": active.is_some(),
                "gateway": active,
            }))?
        );
    } else if let Some(info) = active {
        let ws = info
            .ws_addr
            .as_deref()
            .map(|a| format!(", ws://{a}"))
            .unwrap_or_default();
        println!(
            "Gateway running (pid {}, http://{}{}, mode {}, since {})",
            info.pid, info.http_addr, ws, info.mode, info.started_at
        );
    } else {
        println!("Gateway is not running in {}", data_dir.display());
    }
    Ok(())
}

fn run_key(
    action: &ServeKeyCommand,
    backend: &dyn SecretBackend,
    format: OutputFormat,
) -> Result<()> {
    match action {
        ServeKeyCommand::Create {
            name,
            scope,
            profile,
            rate_limit,
        } => {
            let parsed_scope = match ApiKeyScope::from_str(scope) {
                Ok(s) => s,
                Err(e) => bail_invalid!("{e}"),
            };
            let created = create_key(backend, name, parsed_scope, profile.clone(), *rate_limit)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if format == OutputFormat::Json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "status": "created",
                        "key": created.summary,
                        "apikey": created.plaintext,
                    }))?
                );
            } else {
                println!(
                    "Created gateway API key `{}` (scope: {:?})",
                    created.summary.name, created.summary.scope
                );
                println!(
                    "Save this key now — it is stored only as a SHA-256 hash and cannot be shown again:"
                );
                println!("{}", created.plaintext);
            }
            Ok(())
        }
        ServeKeyCommand::List => {
            let keys = list_keys(backend).map_err(|e| anyhow::anyhow!("{e}"))?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&keys)?);
            } else if keys.is_empty() {
                println!(
                    "No gateway API keys configured. Create one with `stockwise serve key create <name>`."
                );
            } else {
                for k in keys {
                    let prof = k.broker_profile.as_deref().unwrap_or("-");
                    println!(
                        "{:<20} scope={:<8} profile={:<16} rps={}",
                        k.name,
                        format!("{:?}", k.scope).to_ascii_lowercase(),
                        prof,
                        k.rate_limit_rps
                    );
                }
            }
            Ok(())
        }
        ServeKeyCommand::Revoke { name } => {
            revoke_key(backend, name).map_err(|e| anyhow::anyhow!("{e}"))?;
            if format == OutputFormat::Json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "status": "revoked", "name": name }))?
                );
            } else {
                println!("Revoked gateway API key `{name}`.");
            }
            Ok(())
        }
    }
}

/// Start the local StockWise HTTP gateway and unified WebSocket multiplexer.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_server(
    cfg: &WorkspaceConfig,
    host: &str,
    port: u16,
    ws_port: u16,
    ws_max_symbols: usize,
    stale_after_secs: u64,
    mode_raw: &str,
    trust_proxy: &[String],
) -> Result<()> {
    let mode = match GatewayMode::from_str(mode_raw) {
        Ok(m) => m,
        Err(stockwise_gateway::GatewayModeError::LiveRefused) => {
            bail_rejected!(
                "real-money live mode is refused: StockWise gateway runs in analyze/paper mode by \
                 default and never arms live execution over HTTP"
            )
        }
        Err(e) => bail_invalid!("{e}"),
    };

    let mut cidrs = Vec::with_capacity(trust_proxy.len());
    for raw in trust_proxy {
        match IpCidr::from_str(raw) {
            Ok(c) => cidrs.push(c),
            Err(e) => bail_invalid!("{e}"),
        }
    }

    let addr: SocketAddr = format!("{host}:{port}")
        .parse()
        .with_context(|| format!("invalid bind address `{host}:{port}`"))?;
    let ws_bind: SocketAddr = format!("{host}:{ws_port}")
        .parse()
        .with_context(|| format!("invalid WebSocket bind address `{host}:{ws_port}`"))?;

    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("failed to bind StockWise gateway on {addr}"))?;
    let ws_listener = TcpListener::bind(ws_bind)
        .await
        .with_context(|| format!("failed to bind StockWise WebSocket multiplexer on {ws_bind}"))?;
    let bound = listener.local_addr()?;
    let ws_bound = ws_listener.local_addr()?;

    let data_dir = folders::data_dir();
    let _lock = GatewayLock::acquire_with_ws(
        &data_dir,
        bound.to_string(),
        Some(ws_bound.to_string()),
        mode.as_str().to_string(),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))?;

    let paper = PaperBackplane::open(&account::path()).with_context(|| {
        format!(
            "failed to open paper account at {}",
            account::path().display()
        )
    })?;
    let audit = Arc::new(
        AuditLog::open(&data_dir.join("gateway-audit.db"))
            .context("failed to open gateway audit log")?,
    );
    let auth = AuthManager::from_backend(&OsKeyring, cidrs)
        .context("failed to load gateway API keys from OS keyring")?;

    let stale_after_ns = i64::try_from(stale_after_secs.max(1)).unwrap_or(30) * 1_000_000_000_i64;
    let hub = EventHub::new(ws_max_symbols.max(1), stale_after_ns);

    let state = GatewayState::new_with_ws(
        mode,
        paper,
        cfg.risk,
        cfg.charges,
        Arc::new(RouterQuoteProvider),
        audit,
        auth.clone(),
        hub.clone(),
        None,
        Some(data_dir),
    );

    eprintln!(
        "StockWise gateway listening on http://{bound} and ws://{ws_bound} (mode: {}, keys: {}, ws_budget: {})",
        mode.as_str(),
        state.auth.key_count(),
        ws_max_symbols.max(1),
    );
    if state.auth.key_count() == 0 {
        eprintln!(
            "Tip: create a scoped API key with `stockwise serve key create local --scope paper`"
        );
    }

    tokio::select! {
        http_res = serve(listener, state) => http_res.context("HTTP gateway server exited"),
        ws_res = serve_ws(ws_listener, hub, auth) => ws_res.context("WebSocket multiplexer exited"),
    }
}
