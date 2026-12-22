//! 9-command `clap` CLI definitions, output formatters, and Phase 1 handlers.

pub mod config;
pub mod error;
pub mod history;
mod output;
mod paper;
mod record;
mod run;
pub mod runtime;
pub mod statusbar;
pub mod symbols;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use config::WorkspaceConfig;
use error::{bail_invalid, bail_rejected};
use rust_decimal::Decimal;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use stockwise_engine::{CostEstimate, FillTiming};
use stockwise_mcp::{ConnectReport, clients, register_client};
use stockwise_tui::parse_size;
use stockwise_types::{InstrumentId, Price};
use stockwise_venues::{OsKeyring, SecretBackend, is_real};

/// Descriptor for a planned open retail venue adapter.
#[derive(Debug, Clone, Copy)]
pub struct VenueDescriptor {
    /// Stable lowercase venue identifier.
    pub id: &'static str,
    /// Primary market / asset class coverage.
    pub market: &'static str,
    /// Whether API credentials are stored in the OS keyring.
    pub auth_required: bool,
}

/// Planned open retail venues reported by `stockwise venue ls`.
/// Includes 9 authenticated exchange/broker venues plus `keyless_quotes`.
pub const PLANNED_VENUES: &[VenueDescriptor] = &[
    VenueDescriptor {
        id: "binance",
        market: "crypto",
        auth_required: true,
    },
    VenueDescriptor {
        id: "coinbase",
        market: "crypto",
        auth_required: true,
    },
    VenueDescriptor {
        id: "alpaca",
        market: "us",
        auth_required: true,
    },
    VenueDescriptor {
        id: "ibkr",
        market: "global",
        auth_required: true,
    },
    VenueDescriptor {
        id: "keyless_quotes",
        market: "quotes",
        auth_required: false,
    },
    VenueDescriptor {
        id: "zerodha",
        market: "in",
        auth_required: true,
    },
    VenueDescriptor {
        id: "angel",
        market: "in",
        auth_required: true,
    },
    VenueDescriptor {
        id: "upstox",
        market: "in",
        auth_required: true,
    },
    VenueDescriptor {
        id: "dhan",
        market: "in",
        auth_required: true,
    },
    VenueDescriptor {
        id: "fyers",
        market: "in",
        auth_required: true,
    },
];

/// Status row emitted by `stockwise venue ls`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VenueStatus {
    /// Stable venue identifier.
    pub id: &'static str,
    /// Market coverage label.
    pub market: &'static str,
    /// Whether keyring credentials are required.
    pub auth_required: bool,
    /// Keyring status (`"configured"`, `"unconfigured"`, `"keyless"`, or `"keyring-unavailable"`).
    pub status: String,
    /// Secret backend label.
    pub backend: &'static str,
}

/// Output format selected via global `--json` / `--csv` flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    /// Human-readable terminal output.
    Human,
    /// Machine-readable JSON output.
    Json,
    /// RFC 4180 CSV output.
    Csv,
}

/// Structured preview returned after validating an order command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OrderPreview {
    /// Side (`"buy"` or `"sell"`).
    pub side: String,
    /// Canonical uppercase instrument identifier.
    pub symbol: String,
    /// Requested order quantity (strictly positive decimal).
    pub qty: String,
    /// Optional limit price (strictly positive decimal).
    pub limit: Option<String>,
    /// Computed gross notional when `limit` is provided.
    pub estimated_notional: Option<String>,
    /// Execution status label.
    pub status: String,
    /// Whether this command is a dry-run/phase preview.
    pub dry_run: bool,
    /// Estimated slippage, charges and breakeven price.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub costs: Option<CostEstimate>,
}

/// Structured status response for Phase 2–5 subcommands.
#[derive(Debug, Clone, Serialize)]
struct CommandStatus {
    command: &'static str,
    phase: &'static str,
    status: &'static str,
    mode: String,
    detail: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    symbols: Vec<String>,
}

/// Top-level `stockwise` command-line interface.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "stockwise",
    version,
    about = "Pure-Rust algorithmic trading engine, local market-data vault, live terminal desk, and MCP server",
    long_about = None
)]
pub struct Cli {
    /// Zero-setup comma-separated watchlist symbols (e.g. `-w AAPL,BTC-USD`).
    #[arg(short = 'w', long = "watch", global = true, value_delimiter = ',')]
    pub watch: Option<Vec<String>>,

    /// Path to a declarative `stockwise.toml` configuration file.
    #[arg(long = "config", global = true)]
    pub config: Option<PathBuf>,

    /// Emit machine-readable JSON output.
    #[arg(long = "json", global = true, conflicts_with = "csv")]
    pub json: bool,

    /// Emit CSV output.
    #[arg(long = "csv", global = true, conflicts_with = "json")]
    pub csv: bool,

    /// Subcommand to execute (defaults to `tui` when omitted).
    #[command(subcommand)]
    pub command: Option<Command>,
}

impl Cli {
    /// Resolve the requested output format.
    #[must_use]
    pub const fn output_format(&self) -> OutputFormat {
        if self.json {
            OutputFormat::Json
        } else if self.csv {
            OutputFormat::Csv
        } else {
            OutputFormat::Human
        }
    }
}

/// Parse `COLSxROWS` via `stockwise_tui::parse_size` for clap.
fn parse_tui_size(raw: &str) -> std::result::Result<(u16, u16), String> {
    parse_size(raw).map_err(|e| e.to_string())
}

/// `backtest --fill` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum FillPrice {
    /// The close of the bar that gave the signal.
    Close,
    /// The open of the next bar.
    NextOpen,
}

impl From<FillPrice> for FillTiming {
    fn from(price: FillPrice) -> Self {
        match price {
            FillPrice::Close => Self::SameClose,
            FillPrice::NextOpen => Self::NextOpen,
        }
    }
}

/// 9-command CLI tree (`Tui`, `Watch`, `Statusbar`, `Vault`, `Backtest`, `Run`, `Order`, `Venue`, `Mcp`, plus `Connect`).
#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    /// Launch the live interactive terminal desk.
    Tui {
        /// Optional viewport size override (`COLSxROWS`, e.g. `120x40`).
        #[arg(long, value_parser = parse_tui_size)]
        size: Option<(u16, u16)>,
    },
    /// Show one-shot or streaming quotes table.
    Watch {
        /// Symbols to watch (falls back to `-w` or `stockwise.toml` groups).
        symbols: Vec<String>,
        /// Stream live quote updates continuously.
        #[arg(long)]
        stream: bool,
    },
    /// Emit a compact quote/P&L snippet for terminal status bars.
    Statusbar {
        /// Status bar dialect (plain text when omitted).
        #[arg(long, value_enum)]
        format: Option<statusbar::StatusbarFormat>,
        /// Show percent changes only, never a price.
        #[arg(long)]
        pct_only: bool,
    },
    /// Manage local binary `.swv` historical and recorded datasets.
    Vault {
        /// Vault operation.
        #[command(subcommand)]
        action: VaultCommand,
    },
    /// Replay strategies deterministically from `stockwise-vault`.
    Backtest {
        /// Strategy descriptor or WASM module path.
        strategy: String,
        /// Run walk-forward validation.
        #[arg(long)]
        walkforward: bool,
        /// Cross-validate nearby parameter sets (CPCV): how often the best in-sample set ranks at or below the median out of sample (PBO).
        #[arg(long)]
        cpcv: bool,
        /// Number of Monte Carlo bootstrap iterations.
        #[arg(long)]
        monte_carlo: Option<u32>,
        /// Price at which orders fill: the next bar's open (default), or the close of the bar that gave the signal.
        #[arg(long, value_enum)]
        fill: Option<FillPrice>,
        /// Override symbols from configuration.
        #[arg(long, value_delimiter = ',')]
        symbols: Option<Vec<String>>,
        /// First day to test (`YYYY-MM-DD`). Default: every saved bar, or on a first
        /// download the last 5 years (`1d`) or 7 days (`1m`).
        #[arg(long)]
        from: Option<String>,
        /// Last day to test (`YYYY-MM-DD`).
        #[arg(long)]
        to: Option<String>,
        /// Bar size: `1d` or `1m`.
        #[arg(long, default_value = "1d")]
        resolution: String,
    },
    /// Execute strategies against live streaming feeds (`--paper` is default).
    Run {
        /// Strategy descriptor or WASM module path.
        strategy: String,
        /// Run against the simulated paper backplane (default).
        #[arg(long, conflicts_with = "live")]
        paper: bool,
        /// Explicitly opt in to live execution (requires `--yes-live` and valid risk limits).
        #[arg(long, conflicts_with = "paper")]
        live: bool,
        /// Override symbols from configuration.
        #[arg(long, value_delimiter = ',')]
        symbols: Option<Vec<String>>,
        /// Bar size the strategy decides on: `1d` or `1m`, as for `backtest`.
        #[arg(long, default_value = "1d")]
        resolution: String,
        /// Confirm live execution intent when `--live` is specified.
        #[arg(long)]
        yes_live: bool,
        /// Run without attaching the interactive terminal desk.
        #[arg(long)]
        headless: bool,
    },
    /// Preview or submit guarded orders gated by `RiskLimits`.
    Order {
        /// Order action.
        #[command(subcommand)]
        action: OrderCommand,
    },
    /// Manage venue keyring credentials and connectivity.
    Venue {
        /// Venue operation.
        #[command(subcommand)]
        action: VenueCommand,
    },
    /// Run the Model Context Protocol (MCP) server.
    Mcp {
        /// Transport mode (`stdio` or `http`).
        #[arg(long, default_value = "stdio")]
        transport: String,
        /// Optional TCP port for HTTP transport.
        #[arg(long)]
        port: Option<u16>,
    },
    /// Register the `stockwise` MCP server with supported AI hosts.
    Connect {
        /// Target host identifier (e.g. `cursor`, `claude-desktop`, `antigravity`).
        client: Option<String>,
        /// List all supported AI hosts and detection status without modifying files.
        #[arg(long)]
        list: bool,
    },
}

/// Vault management subcommands.
#[derive(Debug, Clone, Subcommand)]
pub enum VaultCommand {
    /// Download a range of finished bars; a second run fetches only what is missing.
    Pull {
        /// Symbol to download.
        symbol: String,
        /// Bar size: `1d` or `1m`.
        #[arg(long, default_value = "1d")]
        resolution: String,
        /// Inclusive start date (`YYYY-MM-DD`). Default: from the first saved bar, or
        /// on a first download 5 years ago (`1d`) or 7 days ago (`1m`).
        #[arg(long)]
        from: Option<String>,
        /// Optional inclusive end date (`YYYY-MM-DD`).
        #[arg(long)]
        to: Option<String>,
    },
    /// Record live streaming events to `.swv` segments.
    Record {
        /// Symbols to record.
        symbols: Vec<String>,
        /// Optional recording duration in seconds.
        #[arg(long)]
        duration_secs: Option<u64>,
    },
    /// List datasets registered in `catalog.db`.
    Ls,
    /// Verify CRC32 checksums of `.swv` segments.
    Verify {
        /// Optional symbol filter.
        #[arg(long)]
        symbol: Option<String>,
    },
    /// Export a vault dataset to CSV or JSON.
    Export {
        /// Symbol to export.
        symbol: String,
        /// File format, `csv` (default) or `json`; `--csv` / `--json` also select it.
        #[arg(long)]
        format: Option<String>,
        /// Optional destination path.
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

/// Order subcommands.
#[derive(Debug, Clone, Subcommand)]
pub enum OrderCommand {
    /// Preview or submit a buy order.
    Buy {
        /// Symbol to buy.
        symbol: String,
        /// Quantity (strictly positive decimal).
        qty: String,
        /// Optional limit price (strictly positive decimal).
        #[arg(long)]
        limit: Option<String>,
        /// Validate and preview without sending.
        #[arg(long)]
        dry_run: bool,
        /// Use intraday instead of delivery charges (Indian symbols, orders that fill at once).
        #[arg(long)]
        intraday: bool,
    },
    /// Preview or submit a sell order.
    Sell {
        /// Symbol to sell.
        symbol: String,
        /// Quantity (strictly positive decimal).
        qty: String,
        /// Optional limit price (strictly positive decimal).
        #[arg(long)]
        limit: Option<String>,
        /// Validate and preview without sending.
        #[arg(long)]
        dry_run: bool,
        /// Use intraday instead of delivery charges (Indian symbols, orders that fill at once).
        #[arg(long)]
        intraday: bool,
    },
    /// Cancel an open order by client or venue order ID.
    Cancel {
        /// Order identifier.
        order_id: String,
    },
    /// Inspect order status.
    Status {
        /// Optional order identifier filter.
        #[arg(long)]
        order_id: Option<String>,
    },
    /// Display current open positions.
    Positions,
}

/// Venue subcommands.
#[derive(Debug, Clone, Subcommand)]
pub enum VenueCommand {
    /// List all planned open retail venues and their OS keyring status.
    Ls,
    /// Store credentials for a venue in the OS keyring.
    Login {
        /// Venue identifier.
        venue: String,
    },
    /// Check session status for one or all venues.
    Status {
        /// Optional venue identifier filter.
        venue: Option<String>,
    },
    /// Test connectivity for a configured venue.
    Test {
        /// Venue identifier.
        venue: String,
    },
}

/// Check the OS keyring status for every planned open venue without writing anything.
#[must_use]
pub fn list_venues(backend: &dyn SecretBackend) -> Vec<VenueStatus> {
    let backend_name = backend.name();
    let keyring_ok = backend.available().is_ok();
    PLANNED_VENUES
        .iter()
        .map(|v| {
            let status = if !v.auth_required {
                "keyless".to_string()
            } else if !keyring_ok {
                "keyring-unavailable".to_string()
            } else {
                let account = format!("venue:{}", v.id);
                match backend.get(&account) {
                    Ok(Some(secret)) if is_real(&secret) => "configured".to_string(),
                    Ok(_) => "unconfigured".to_string(),
                    Err(_) => "keyring-unavailable".to_string(),
                }
            };
            VenueStatus {
                id: v.id,
                market: v.market,
                auth_required: v.auth_required,
                status,
                backend: backend_name,
            }
        })
        .collect()
}

/// Register a single MCP host or list all 14 supported hosts relative to `home`.
pub fn run_connect_with_home(
    client_id: Option<&str>,
    list: bool,
    home: &Path,
    bin_path: &Path,
) -> Result<Vec<ConnectReport>> {
    let all = clients(home);
    if list || client_id.is_none() {
        return Ok(all
            .iter()
            .map(|c| {
                let installed = stockwise_mcp::connect::detected(c);
                ConnectReport {
                    client: c.id.to_string(),
                    status: if installed {
                        "detected".to_string()
                    } else {
                        "not-detected".to_string()
                    },
                    config_path: c.paths.first().cloned(),
                    backup_path: None,
                    skill_path: c
                        .skills
                        .as_ref()
                        .map(|p| p.join("stockwise").join("SKILL.md")),
                    detail: c.name.to_string(),
                }
            })
            .collect());
    }

    let target = client_id.unwrap_or_default();
    let client = all
        .iter()
        .find(|c| c.id.eq_ignore_ascii_case(target))
        .with_context(|| {
            format!(
                "unknown MCP client `{target}`; run `stockwise connect --list` to inspect supported hosts"
            )
        })?;
    Ok(vec![register_client(client, bin_path)?])
}

/// Validate an order preview against canonical types and configured `RiskLimits`.
///
/// `reduces` says that the order only shrinks a position. Like the real order it then passes the
/// kill switch and the order size limit.
pub fn validate_order_preview(
    cfg: &WorkspaceConfig,
    side: &str,
    symbol_raw: &str,
    qty_raw: &str,
    limit_raw: Option<&str>,
    reduces: bool,
) -> Result<OrderPreview> {
    let side_norm = side.trim().to_ascii_lowercase();
    if !matches!(side_norm.as_str(), "buy" | "sell") {
        bail_invalid!("invalid order side `{side}`: expected `buy` or `sell`");
    }
    symbols::refuse_for_order(symbol_raw)?;
    let instrument: InstrumentId = symbol_raw
        .parse()
        .with_context(|| format!("invalid symbol `{symbol_raw}`"))?;
    let qty = Decimal::from_str(qty_raw.trim())
        .with_context(|| format!("invalid decimal quantity `{qty_raw}`"))?;
    if qty <= Decimal::ZERO {
        bail_invalid!("order quantity must be strictly positive, got {qty}");
    }

    let limit_price = match limit_raw {
        None => None,
        Some(raw) => {
            let dec = Decimal::from_str(raw.trim())
                .with_context(|| format!("invalid limit price `{raw}`"))?;
            Some(Price::try_new(dec).with_context(|| format!("invalid limit price `{raw}`"))?)
        }
    };

    cfg.risk
        .validate()
        .context("risk configuration is invalid")?;
    if cfg.risk.kill_switch_armed && !reduces {
        bail_rejected!("order blocked: kill switch is armed in risk configuration");
    }

    let estimated_notional = if let Some(px) = limit_price {
        let notional = qty
            .checked_mul(px.as_decimal())
            .context("order notional calculation overflowed")?;
        if notional > cfg.risk.max_order_notional && !reduces {
            bail_rejected!(
                "order blocked: notional {notional} exceeds max_order_notional {}",
                cfg.risk.max_order_notional
            );
        }
        Some(notional.to_string())
    } else {
        // Without a live quote feed (Phase 2), market orders cannot prove compliance with
        // max_order_notional. Require an explicit `--limit` price until live marks are wired.
        bail_invalid!(
            "market order preview requires `--limit` price to enforce max_order_notional ({}) before live feeds arrive in Phase 2",
            cfg.risk.max_order_notional
        );
    };

    Ok(OrderPreview {
        side: side_norm,
        symbol: instrument.to_string(),
        qty: qty.to_string(),
        limit: limit_price.map(|p| p.to_string()),
        estimated_notional,
        status: "validated-phase-3-pending".to_string(),
        dry_run: true,
        costs: None,
    })
}

/// Dispatch the parsed CLI command.
pub async fn dispatch(cli: &Cli) -> Result<()> {
    let format = cli.output_format();

    // Config- and watchlist-independent commands must work even when `./stockwise.toml`
    // is malformed or `-w` contains an invalid symbol.
    match &cli.command {
        Some(Command::Connect { client, list }) => {
            let home = dirs::home_dir()
                .context("cannot determine home directory for `connect` command")?;
            let bin_path = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("stockwise"));
            let reports = run_connect_with_home(client.as_deref(), *list, &home, &bin_path)?;
            return emit_connect_reports(format, &reports);
        }
        Some(Command::Venue {
            action: VenueCommand::Ls,
        }) => {
            let keyring = OsKeyring;
            let statuses = list_venues(&keyring);
            return emit_venues(format, &statuses);
        }
        Some(Command::Venue {
            action: VenueCommand::Status { venue },
        }) => {
            if let Some(v) = venue {
                ensure_known_venue(v)?;
            }
            let keyring = OsKeyring;
            let statuses: Vec<VenueStatus> = list_venues(&keyring)
                .into_iter()
                .filter(|s| {
                    venue
                        .as_deref()
                        .is_none_or(|filter| s.id.eq_ignore_ascii_case(filter))
                })
                .collect();
            return emit_venues(format, &statuses);
        }
        _ => {}
    }

    let cfg = load_config(cli.config.as_deref())?;

    match &cli.command {
        None | Some(Command::Tui { .. }) => {
            let effective_symbols = resolve_symbols(&cfg, cli.watch.as_deref())?;
            if format == OutputFormat::Human {
                runtime::run_tui(&cfg, &effective_symbols).await
            } else {
                runtime::run_watch(&cfg, &effective_symbols, false, format).await
            }
        }
        Some(Command::Watch { symbols, stream }) => {
            let watch_list = if symbols.is_empty() {
                resolve_symbols(&cfg, cli.watch.as_deref())?
            } else {
                parse_symbol_list(symbols)?
            };
            runtime::run_watch(&cfg, &watch_list, *stream, format).await
        }
        Some(Command::Statusbar {
            format: bar,
            pct_only,
        }) => {
            let effective_symbols = resolve_symbols(&cfg, cli.watch.as_deref())?;
            statusbar::run_statusbar(&effective_symbols, *bar, *pct_only, format).await
        }
        Some(Command::Vault { action }) => runtime::run_vault(action, format).await,
        Some(Command::Backtest {
            strategy,
            walkforward,
            cpcv,
            monte_carlo,
            fill,
            symbols,
            from,
            to,
            resolution,
        }) => {
            let watch_list = match symbols {
                Some(list) => parse_symbol_list(list)?,
                None => resolve_symbols(&cfg, cli.watch.as_deref())?,
            };
            runtime::run_backtest(
                &cfg,
                strategy,
                *walkforward,
                *cpcv,
                *monte_carlo,
                &history::BarQuery {
                    symbols: watch_list,
                    from: from.clone(),
                    to: to.clone(),
                    resolution: resolution.clone(),
                },
                fill.map_or_else(FillTiming::default, FillTiming::from),
                format,
            )
            .await
        }
        Some(Command::Run {
            strategy,
            symbols,
            resolution,
            live,
            yes_live,
            ..
        }) => {
            cfg.risk
                .validate()
                .context("risk configuration is invalid")?;
            if *live {
                if !*yes_live {
                    bail_rejected!(
                        "live run blocked: pass `--yes-live` to confirm live execution intent"
                    );
                }
                if cfg.risk.kill_switch_armed {
                    bail_rejected!("live run blocked: kill switch is armed in risk configuration");
                }
            }
            if *live {
                return run::live(&cfg, strategy, *yes_live);
            }
            let list = match symbols {
                Some(list) => parse_symbol_list(list)?,
                None => resolve_symbols(&cfg, cli.watch.as_deref())?,
            };
            run::paper(&cfg, strategy, &list, resolution, format).await
        }
        Some(Command::Order { action }) => match action {
            OrderCommand::Buy {
                symbol,
                qty,
                limit,
                dry_run,
                intraday,
            } => {
                paper::order(
                    &cfg,
                    stockwise_types::Side::Buy,
                    symbol,
                    qty,
                    limit.as_deref(),
                    *dry_run,
                    *intraday,
                    format,
                )
                .await
            }
            OrderCommand::Sell {
                symbol,
                qty,
                limit,
                dry_run,
                intraday,
            } => {
                paper::order(
                    &cfg,
                    stockwise_types::Side::Sell,
                    symbol,
                    qty,
                    limit.as_deref(),
                    *dry_run,
                    *intraday,
                    format,
                )
                .await
            }
            OrderCommand::Cancel { order_id } => paper::cancel(&cfg, order_id, format).await,
            OrderCommand::Status { order_id } => {
                paper::status(&cfg, order_id.as_deref(), format).await
            }
            OrderCommand::Positions => paper::positions(&cfg, format).await,
        },
        Some(Command::Venue { action }) => match action {
            VenueCommand::Ls | VenueCommand::Status { .. } => {
                unreachable!("handled before loading config")
            }
            VenueCommand::Login { venue } => {
                ensure_known_venue(venue)?;
                runtime::run_venue_login(venue, format)
            }
            VenueCommand::Test { venue } => {
                ensure_known_venue(venue)?;
                runtime::run_venue_test(venue, format).await
            }
        },
        Some(Command::Mcp { transport, port }) => {
            let transport_norm = transport.trim().to_ascii_lowercase();
            if !matches!(transport_norm.as_str(), "stdio" | "http") {
                bail_invalid!(
                    "unsupported MCP transport `{transport}`: expected `stdio` or `http`"
                );
            }
            if transport_norm == "stdio" && port.is_some() {
                bail_invalid!("`--port` is only valid with `--transport http`");
            }
            if *port == Some(0) {
                bail_invalid!("`--port` must be in 1..=65535");
            }
            runtime::run_mcp(&cfg, &transport_norm, *port).await
        }
        Some(Command::Connect { .. }) => unreachable!("handled before loading config"),
    }
}

fn load_config(explicit_path: Option<&Path>) -> Result<WorkspaceConfig> {
    match explicit_path {
        Some(path) => WorkspaceConfig::load_from_path(path)
            .with_context(|| format!("failed to load config {}", path.display())),
        None => {
            for path in WorkspaceConfig::default_config_paths() {
                match std::fs::symlink_metadata(&path) {
                    Ok(_) => {
                        return WorkspaceConfig::load_from_path(&path).with_context(|| {
                            format!(
                                "failed to load config {} (legacy v0.8.2 configs are incompatible with v0.9.0; back up/move it or pass `--config <file>`)",
                                path.display()
                            )
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => {
                        return Err(e).with_context(|| {
                            format!("failed to inspect config {}", path.display())
                        });
                    }
                }
            }
            let _ = WorkspaceConfig::load_default_with_path;
            Ok(WorkspaceConfig::default())
        }
    }
}

fn parse_symbol_list(raw: &[String]) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(raw.len());
    for item in raw {
        let id = symbols::resolve(item)
            .parse::<InstrumentId>()
            .with_context(|| format!("invalid symbol `{item}`"))?;
        out.push(id.to_string());
    }
    Ok(out)
}

fn resolve_symbols(cfg: &WorkspaceConfig, watch_flag: Option<&[String]>) -> Result<Vec<String>> {
    if let Some(flag) = watch_flag {
        return parse_symbol_list(flag);
    }
    Ok(cfg
        .all_watch_symbols()
        .into_iter()
        .map(|id| id.to_string())
        .collect())
}

fn ensure_known_venue(id: &str) -> Result<()> {
    if PLANNED_VENUES.iter().any(|v| v.id.eq_ignore_ascii_case(id)) {
        return Ok(());
    }
    let allowed: Vec<&str> = PLANNED_VENUES.iter().map(|v| v.id).collect();
    bail_invalid!(
        "unknown venue `{id}`; planned venues: {}",
        allowed.join(", ")
    );
}

fn csv_escape(field: &str) -> String {
    // Mitigate spreadsheet formula injection for untrusted strings beginning with formula
    // leaders while leaving plain numeric values (e.g. `-10.50`) untouched.
    let needs_prefix = matches!(
        field.as_bytes().first(),
        Some(b'=' | b'+' | b'@' | b'\t' | b'\r')
    ) || (field.starts_with('-') && Decimal::from_str(field).is_err());
    let neutralized;
    let cell = if needs_prefix {
        neutralized = format!("'{field}");
        neutralized.as_str()
    } else {
        field
    };
    if cell.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", cell.replace('"', "\"\""))
    } else {
        cell.to_string()
    }
}

/// Format venue status rows as RFC 4180 CSV.
#[must_use]
pub fn format_venues_csv(statuses: &[VenueStatus]) -> String {
    let mut out = String::from("id,market,auth_required,status,backend\n");
    for s in statuses {
        out.push_str(&format!(
            "{},{},{},{},{}\n",
            csv_escape(s.id),
            csv_escape(s.market),
            s.auth_required,
            csv_escape(&s.status),
            csv_escape(s.backend),
        ));
    }
    out
}

fn emit_venues(format: OutputFormat, statuses: &[VenueStatus]) -> Result<()> {
    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(statuses)?);
        }
        OutputFormat::Csv => {
            print!("{}", format_venues_csv(statuses));
        }
        OutputFormat::Human => {
            println!(
                "{:<16} {:<8} {:<6} {:<20} BACKEND",
                "VENUE", "MARKET", "AUTH", "STATUS"
            );
            for s in statuses {
                println!(
                    "{:<16} {:<8} {:<6} {:<20} {}",
                    s.id,
                    s.market,
                    if s.auth_required { "yes" } else { "no" },
                    s.status,
                    s.backend
                );
            }
        }
    }
    Ok(())
}

fn emit_connect_reports(format: OutputFormat, reports: &[ConnectReport]) -> Result<()> {
    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(reports)?);
        }
        OutputFormat::Csv => {
            println!("client,status,config_path,backup_path,skill_path,detail");
            for r in reports {
                let cfg = r
                    .config_path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                let bak = r
                    .backup_path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                let skill = r
                    .skill_path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                println!(
                    "{},{},{},{},{},{}",
                    csv_escape(&r.client),
                    csv_escape(&r.status),
                    csv_escape(&cfg),
                    csv_escape(&bak),
                    csv_escape(&skill),
                    csv_escape(&r.detail),
                );
            }
        }
        OutputFormat::Human => {
            for r in reports {
                println!("{:<16} {:<14} {}", r.client, r.status, r.detail);
            }
        }
    }
    Ok(())
}

fn emit_order_preview(format: OutputFormat, preview: &OrderPreview) -> Result<()> {
    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(preview)?);
        }
        OutputFormat::Csv => {
            println!(
                "side,symbol,qty,limit,estimated_notional,status,dry_run,cost_model,currency,fill_price,slippage,fees,exit_fees,breakeven_price"
            );
            let costs = preview.costs.as_ref().map_or_else(
                || ",,,,,,".to_string(),
                |c| {
                    format!(
                        "{},{},{},{},{},{},{}",
                        csv_escape(&c.model),
                        c.currency.code(),
                        c.fill_price,
                        c.slippage,
                        c.fees,
                        c.exit_fees,
                        c.breakeven_price.map(|p| p.to_string()).unwrap_or_default()
                    )
                },
            );
            println!(
                "{},{},{},{},{},{},{},{costs}",
                csv_escape(&preview.side),
                csv_escape(&preview.symbol),
                csv_escape(&preview.qty),
                csv_escape(preview.limit.as_deref().unwrap_or("")),
                csv_escape(preview.estimated_notional.as_deref().unwrap_or("")),
                csv_escape(&preview.status),
                preview.dry_run
            );
        }
        OutputFormat::Human => {
            println!(
                "[{}] {} {} {}{}",
                preview.status,
                preview.side.to_ascii_uppercase(),
                preview.qty,
                preview.symbol,
                preview
                    .limit
                    .as_deref()
                    .map(|l| format!(" @ {l}"))
                    .unwrap_or_default()
            );
            if let Some(c) = &preview.costs {
                print!("{}", format_costs(&preview.side, c));
            }
        }
    }
    Ok(())
}

/// Human-readable cost block for an order preview; zero charge lines are left out.
fn format_costs(side: &str, c: &CostEstimate) -> String {
    let ccy = c.currency.code();
    // Only market orders carry slippage; a limit order may fill at a better price.
    let fill = if c.slippage.is_zero() {
        "Fill at limit"
    } else {
        "Expected fill"
    };
    let mut out = format!("  {fill} : {} {ccy}\n", c.fill_price);
    if !c.slippage.is_zero() {
        out.push_str(&format!("  Slippage      : {} {ccy}\n", c.slippage));
    }
    out.push_str(&format!(
        "  Charges       : {} {ccy} ({})\n",
        c.fees, c.model
    ));
    for (label, amount) in [
        ("Brokerage", c.charges.brokerage),
        ("STT", c.charges.stt),
        ("Exchange", c.charges.exchange),
        ("SEBI", c.charges.sebi),
        ("GST", c.charges.gst),
        ("Stamp duty", c.charges.stamp),
        ("DP charge", c.charges.dp),
    ] {
        if !amount.is_zero() {
            out.push_str(&format!("    {label:<12}: {}\n", amount.normalize()));
        }
    }
    out.push_str(&format!("  Cost to close : {} {ccy}\n", c.exit_fees));
    let label = if side == "buy" {
        "Breakeven     "
    } else {
        "Breakeven (if this opens a short)"
    };
    out.push_str(&match c.breakeven_price {
        Some(price) => format!("  {label}: {price} {ccy}\n"),
        None => format!("  {label}: none, no price recovers the charges\n"),
    });
    out
}

fn emit_status(format: OutputFormat, status: &CommandStatus) -> Result<()> {
    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(status)?);
        }
        OutputFormat::Csv => {
            println!("command,phase,status,mode,symbols,detail");
            println!(
                "{},{},{},{},{},{}",
                csv_escape(status.command),
                csv_escape(status.phase),
                csv_escape(status.status),
                csv_escape(&status.mode),
                csv_escape(&status.symbols.join(" ")),
                csv_escape(&status.detail),
            );
        }
        OutputFormat::Human => {
            println!(
                "[{} | {} | mode={}] {}",
                status.command, status.phase, status.mode, status.detail
            );
            if !status.symbols.is_empty() {
                println!("symbols: {}", status.symbols.join(", "));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use stockwise_venues::{MemoryKeyring, SecretBackend};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "stockwise-cli-test-{tag}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn cli_supports_zero_setup_watch_flag_and_all_subcommands() {
        let cli = Cli::try_parse_from(["stockwise", "-w", "AAPL,BTC-USD"]).unwrap();
        assert_eq!(cli.watch.unwrap(), vec!["AAPL", "BTC-USD"]);

        let run_paper = Cli::try_parse_from(["stockwise", "run", "momentum.toml"]).unwrap();
        assert!(matches!(
            run_paper.command,
            Some(Command::Run { live: false, .. })
        ));

        let run_live =
            Cli::try_parse_from(["stockwise", "run", "momentum.toml", "--live"]).unwrap();
        assert!(matches!(
            run_live.command,
            Some(Command::Run { live: true, .. })
        ));

        // --paper and --live are mutually exclusive.
        assert!(Cli::try_parse_from(["stockwise", "run", "m.toml", "--paper", "--live"]).is_err());

        // --json and --csv are mutually exclusive.
        assert!(Cli::try_parse_from(["stockwise", "--json", "--csv", "venue", "ls"]).is_err());

        // All remaining command groups parse cleanly.
        assert!(Cli::try_parse_from(["stockwise", "tui", "--size", "120x40"]).is_ok());
        assert!(Cli::try_parse_from(["stockwise", "tui", "--size", "5x5"]).is_err());
        assert!(Cli::try_parse_from(["stockwise", "watch", "AAPL", "--stream"]).is_ok());
        assert!(Cli::try_parse_from(["stockwise", "statusbar"]).is_ok());
        assert!(Cli::try_parse_from(["stockwise", "vault", "ls"]).is_ok());
        assert!(Cli::try_parse_from(["stockwise", "vault", "pull", "AAPL"]).is_ok());
        assert!(Cli::try_parse_from(["stockwise", "vault", "record", "AAPL"]).is_ok());
        assert!(Cli::try_parse_from(["stockwise", "vault", "verify"]).is_ok());
        assert!(Cli::try_parse_from(["stockwise", "vault", "export", "AAPL"]).is_ok());
        assert!(Cli::try_parse_from(["stockwise", "backtest", "breakout", "--cpcv"]).is_ok());
        assert!(Cli::try_parse_from(["stockwise", "order", "buy", "AAPL", "10"]).is_ok());
        assert!(Cli::try_parse_from(["stockwise", "order", "positions"]).is_ok());
        assert!(Cli::try_parse_from(["stockwise", "venue", "ls", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["stockwise", "mcp"]).is_ok());
        assert!(Cli::try_parse_from(["stockwise", "connect", "cursor"]).is_ok());
    }

    #[test]
    fn venue_ls_reports_all_planned_venues_with_keyring_status() {
        let kr = MemoryKeyring::new();
        kr.set("venue:binance", r#"{"key":"k"}"#).unwrap();

        let statuses = list_venues(&kr);
        let ids: Vec<&str> = statuses.iter().map(|v| v.id).collect();
        assert_eq!(
            ids,
            vec![
                "binance",
                "coinbase",
                "alpaca",
                "ibkr",
                "keyless_quotes",
                "zerodha",
                "angel",
                "upstox",
                "dhan",
                "fyers",
            ]
        );
        let binance = statuses.iter().find(|v| v.id == "binance").unwrap();
        assert!(binance.auth_required);
        assert_eq!(binance.status, "configured");

        let alpaca = statuses.iter().find(|v| v.id == "alpaca").unwrap();
        assert!(alpaca.auth_required);
        assert_eq!(alpaca.status, "unconfigured");

        let keyless = statuses.iter().find(|v| v.id == "keyless_quotes").unwrap();
        assert!(!keyless.auth_required);
        assert_eq!(keyless.status, "keyless");

        let csv = format_venues_csv(&statuses);
        assert!(csv.starts_with("id,market,auth_required,status,backend\n"));
        assert!(csv.contains("binance,crypto,true,configured,in-memory keyring"));
    }

    #[test]
    fn connect_registers_client_in_isolated_temp_home() {
        let tmp = TempDir::new("connect");
        let bin = PathBuf::from("/usr/local/bin/stockwise");
        let reports = run_connect_with_home(Some("cursor"), false, &tmp.0, &bin).unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].client, "cursor");
        assert_eq!(reports[0].status, "connected");
        let cfg_path = reports[0].config_path.as_ref().unwrap();
        let raw = std::fs::read_to_string(cfg_path).unwrap();
        let val: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            val["mcpServers"]["stockwise"]["command"],
            "/usr/local/bin/stockwise"
        );

        let all = run_connect_with_home(None, true, &tmp.0, &bin).unwrap();
        assert_eq!(all.len(), stockwise_mcp::CLIENT_IDS.len());
    }

    #[test]
    fn order_validation_enforces_kill_switch_and_notional_limit() {
        let mut cfg = config::WorkspaceConfig::default();
        let res = validate_order_preview(&cfg, "buy", "AAPL", "10", Some("150.00"), false).unwrap();
        assert_eq!(res.estimated_notional.as_deref(), Some("1500.00"));
        assert!(res.dry_run);

        // Zero/negative quantity and non-positive limit rejected
        assert!(validate_order_preview(&cfg, "buy", "AAPL", "0", Some("150.00"), false).is_err());
        assert!(validate_order_preview(&cfg, "buy", "AAPL", "-5", Some("150.00"), false).is_err());
        assert!(validate_order_preview(&cfg, "buy", "AAPL", "1", Some("-10.00"), false).is_err());

        // Exceeds max_order_notional
        cfg.risk.max_order_notional = rust_decimal_macros::dec!(1000);
        let too_big = validate_order_preview(&cfg, "buy", "AAPL", "10", Some("150.00"), false);
        assert!(too_big.is_err());

        // Kill switch armed
        cfg.risk.max_order_notional = rust_decimal_macros::dec!(100000);
        cfg.risk.kill_switch_armed = true;
        let killed = validate_order_preview(&cfg, "buy", "AAPL", "1", Some("150.00"), false);
        assert!(killed.is_err());

        // Invalid side and unbounded market order rejected
        cfg.risk.kill_switch_armed = false;
        assert!(validate_order_preview(&cfg, "short", "AAPL", "1", Some("150.00"), false).is_err());
        assert!(validate_order_preview(&cfg, "buy", "AAPL", "1", None, false).is_err());

        // Spreadsheet formula neutralization preserves negative decimals
        assert_eq!(csv_escape("=SUM(A1:A2)"), "'=SUM(A1:A2)");
        assert_eq!(csv_escape("-10.50"), "-10.50");
        assert_eq!(csv_escape("-cmd"), "'-cmd");
    }

    #[tokio::test]
    async fn intraday_is_refused_for_symbols_outside_india() {
        for side in ["buy", "sell"] {
            for dry_run in [true, false] {
                let mut argv = vec!["stockwise", "order", side, "AAPL", "1", "--intraday"];
                if dry_run {
                    argv.push("--dry-run");
                }
                let cli = Cli::try_parse_from(argv).unwrap();
                let Some(Command::Order { action }) = &cli.command else {
                    panic!("expected an order command");
                };
                assert!(matches!(
                    action,
                    OrderCommand::Buy { intraday: true, .. }
                        | OrderCommand::Sell { intraday: true, .. }
                ));
                let err = dispatch(&cli).await.unwrap_err();
                assert!(
                    matches!(
                        err.downcast_ref::<error::CliError>(),
                        Some(error::CliError::InvalidInput(m)) if m.contains("--intraday")
                    ),
                    "{err:#}"
                );
            }
        }
    }

    #[tokio::test]
    async fn config_independent_commands_succeed_with_broken_config_and_bad_watch() {
        let tmp = TempDir::new("broken-cfg");
        let broken = tmp.0.join("stockwise.toml");
        std::fs::write(&broken, "this is = [not valid toml").unwrap();
        let broken_str = broken.to_str().unwrap();

        let connect_cli = Cli::try_parse_from([
            "stockwise",
            "--config",
            broken_str,
            "-w",
            "BINANCE:",
            "connect",
            "--list",
            "--json",
        ])
        .unwrap();
        assert!(dispatch(&connect_cli).await.is_ok());

        let venue_ls_cli = Cli::try_parse_from([
            "stockwise",
            "--config",
            broken_str,
            "-w",
            "BINANCE:",
            "venue",
            "ls",
            "--json",
        ])
        .unwrap();
        assert!(dispatch(&venue_ls_cli).await.is_ok());

        let venue_status_cli = Cli::try_parse_from([
            "stockwise",
            "--config",
            broken_str,
            "-w",
            "BINANCE:",
            "venue",
            "status",
            "keyless_quotes",
            "--json",
        ])
        .unwrap();
        assert!(dispatch(&venue_status_cli).await.is_ok());

        // Config-dependent commands still fail loudly on a malformed config.
        let statusbar_cli =
            Cli::try_parse_from(["stockwise", "--config", broken_str, "statusbar"]).unwrap();
        assert!(dispatch(&statusbar_cli).await.is_err());
    }
}
