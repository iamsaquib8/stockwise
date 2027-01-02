//! `clap` CLI definitions, output formatters, and Phase 1 handlers.

mod account;
mod actions;
mod alerts;
mod best_days;
pub mod bhavcopy;
mod broker;
mod compare;
pub mod complete;
pub mod config;
mod dashboard;
mod data_copy;
pub mod deprecated;
pub mod error;
mod exchange_time;
mod figures;
mod folder;
mod grid;
pub mod history;
mod holdings;
#[cfg(feature = "personal")]
mod ipo;
mod kite_order;
mod last_test;
mod listed;
mod monthly;
mod openalgo;
mod orders;
mod output;
mod own;
mod own_dividends;
mod paper;
mod paper_trades;
mod pause;
mod portfolio;
mod practice_order;
mod queue;
mod quotes;
mod real_for_ai;
mod record;
mod references;
mod rename;
mod report;
mod report_html;
mod returns;
pub mod risk;
mod run;
mod run_compare;
mod run_days;
mod run_log;
mod run_status;
pub mod runtime;
mod screens;
#[cfg(test)]
mod second_source_tests;
mod signals;
#[cfg(test)]
mod stable_tests;
pub mod statusbar;
mod symbol_file;
pub mod symbols;
mod tested;
mod vault_check;
mod watchlist;

use anyhow::{Context, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use clap::{Parser, Subcommand, ValueEnum};
use config::WorkspaceConfig;
use error::{bail_invalid, bail_rejected};
use rust_decimal::Decimal;
use serde::Serialize;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use stockwise_engine::{CostEstimate, FillModel, FillTiming};
use stockwise_mcp::{ConnectReport, clients, register_client};
use stockwise_tui::parse_size;
use stockwise_types::folders;
use stockwise_venues::feeds::bhavcopy::ENABLED;
use stockwise_venues::{Login, LoginState, OsKeyring, SecretBackend, is_real, session};
use symbol_file::SymbolFile;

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
/// The exchanges and brokers, `keyless_quotes`, and a second source of prices.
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
    VenueDescriptor {
        id: "openalgo",
        market: "in",
        auth_required: true,
    },
    VenueDescriptor {
        id: "massive",
        market: "us",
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
    /// Whether the saved login still looks valid, for brokers whose logins expire.
    pub login: Option<LoginState>,
    /// When the saved login expires, if known.
    pub login_expires_at: Option<DateTime<Utc>>,
    /// Which quotes come from here with the settings in use. Set by [`name_quotes`].
    pub quotes: Option<&'static str>,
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
    /// The price a stop order waits for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop: Option<String>,
    /// Computed gross notional when `limit` is provided.
    pub estimated_notional: Option<String>,
    /// Execution status label.
    pub status: String,
    /// Whether this is a preview that sent nothing.
    pub dry_run: bool,
    /// Estimated slippage, charges and breakeven price.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub costs: Option<CostEstimate>,
}

/// Structured status response of `venue test`.
#[derive(Debug, Clone, Serialize)]
struct CommandStatus {
    command: &'static str,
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
    about = "Quotes, backtests and paper trading for US and Indian shares and crypto, in your terminal",
    after_help = "Example: stockwise watch AAPL TCS.NS NIFTY",
    long_about = None
)]
pub struct Cli {
    /// Your watchlist, comma separated (e.g. `-w AAPL,INFY.NS`).
    #[arg(short = 'w', long = "watch", global = true, value_delimiter = ',')]
    pub watch: Option<Vec<String>>,

    /// Settings file to use instead of `stockwise.toml`.
    #[arg(long = "config", global = true)]
    pub config: Option<PathBuf>,

    /// Save everything in this folder: the paper account, prices, settings and caches.
    /// `STOCKWISE_DATA_DIR` does the same for every command.
    #[arg(long = "data-dir", global = true, value_name = "FOLDER")]
    pub data_dir: Option<PathBuf>,

    /// Use this paper account instead of the usual one. `order account new NAME` makes one.
    #[arg(long = "account", global = true, value_name = "NAME")]
    pub account: Option<String>,

    /// Print JSON instead of text.
    #[arg(long = "json", global = true, conflicts_with = "csv")]
    pub json: bool,

    /// Print CSV instead of text.
    #[arg(long = "csv", global = true, conflicts_with = "json")]
    pub csv: bool,

    /// With `--json` or `--csv`: the version of the output that you can read, for scripts. This
    /// StockWise writes version 1, and a command that needs another one is refused before it starts.
    #[arg(long = "output-version", global = true, value_name = "N", value_parser = output_version)]
    pub output_version: Option<u32>,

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

/// Version of the `--json` and `--csv` output. It goes up when a key, a column or its meaning changes or
/// goes away, and stays when something is added.
pub const OUTPUT_VERSION: u32 = 1;

/// Accept only the version that is written.
fn output_version(raw: &str) -> std::result::Result<u32, String> {
    match raw.parse() {
        Ok(OUTPUT_VERSION) => Ok(OUTPUT_VERSION),
        Ok(asked) if asked > OUTPUT_VERSION => Err(format!(
            "this StockWise writes output version {OUTPUT_VERSION}; update stockwise for a newer one"
        )),
        _ => Err(format!(
            "this StockWise writes output version {OUTPUT_VERSION}"
        )),
    }
}

/// Parse `COLSxROWS` via `stockwise_tui::parse_size` for clap.
fn parse_tui_size(raw: &str) -> std::result::Result<(u16, u16), String> {
    parse_size(raw).map_err(|e| e.to_string())
}

/// `backtest --cash`.
fn parse_cash(raw: &str) -> std::result::Result<Decimal, String> {
    let amount = Decimal::from_str(raw.trim()).map_err(|_| {
        "give an amount such as 500000, without separators or a currency".to_string()
    })?;
    if amount <= Decimal::ZERO {
        return Err("it must be more than zero".into());
    }
    Ok(amount)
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

/// An on or off value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Switch {
    On,
    Off,
}

/// A question only the user can answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum YesNo {
    Yes,
    No,
}

/// CLI tree (`Tui`, `Watch`, `Dashboard`, `Report`, `Statusbar`, `Holdings`, `Vault`, `Backtest`, `Signal`, `Screen`, `Run`, `Compare`, `Order`, `Venue`, `Mcp`, plus `Connect`).
#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    /// Open the live full-screen desk (the default command).
    #[command(after_help = "Example: stockwise tui --size 120x40")]
    Tui {
        /// Screen size to draw, as `COLSxROWS` (e.g. `120x40`).
        #[arg(long, value_parser = parse_tui_size)]
        size: Option<(u16, u16)>,
    },
    /// Show prices and the day's change.
    #[command(after_help = "Example: stockwise watch AAPL TCS NIFTY --stream")]
    Watch {
        /// US tickers (AAPL), Indian ones (INFY.NS), indices (NIFTY) or crypto (BTC-USD).
        /// Default: `-w`, or the groups in `stockwise.toml`.
        symbols: Vec<String>,
        /// Keep updating until Ctrl+C.
        #[arg(long)]
        stream: bool,
        /// Tell me when a condition comes true, e.g. "AAPL > 350", "INFY.NS < 1200",
        /// "NVDA -5%" or "^NSEI crosses 26000". Repeatable.
        #[arg(long = "alert", value_name = "CONDITION", requires = "stream")]
        alerts: Vec<String>,
        /// Also send `--alert` conditions to these targets: desktop, webhook, slack, discord,
        /// telegram or pagerduty.
        #[arg(long, value_name = "TARGET", requires = "alerts",
              value_parser = alerts::Target::NAMES, value_delimiter = ',')]
        notify: Vec<String>,
        /// Show what your holdings (typed `[[lots]]` and imported ones) are worth and did today.
        #[arg(long, conflicts_with_all = ["symbols", "stream"])]
        portfolio: bool,
        /// With `--portfolio`: the paper account instead of your holdings.
        #[arg(long, requires = "portfolio")]
        paper: bool,
    },
    /// Experimental IPO analysis & post-listing anchor lock-in tracker (`--features personal`).
    #[cfg(feature = "personal")]
    #[command(after_help = "Example: stockwise ipo list")]
    Ipo {
        #[command(subcommand)]
        action: ipo::IpoCommand,
    },
    /// Open a private page in your browser: what changed today, why, and what needs attention.
    ///
    /// Only this computer can open the page, and it only reads. `--json` prints the same once.
    #[command(after_help = "Example: stockwise dashboard")]
    Dashboard {
        /// Port on this computer.
        #[arg(long, default_value_t = dashboard::DEFAULT_PORT)]
        port: u16,
        /// Print the address without opening the browser.
        #[arg(long)]
        no_open: bool,
    },
    /// Write one page about a month: your real shares, each paper strategy, and the index.
    ///
    /// Prints the report and saves it as a private page that opens in your browser. Real and paper money are never
    /// added together. It is a record of the past and gives no advice.
    #[command(after_help = "Example: stockwise report --month 2026-11")]
    Report {
        /// Month to report on (`YYYY-MM`). Default: the last one that is over.
        #[arg(long)]
        month: Option<String>,
        /// Save the page without opening the browser.
        #[arg(long)]
        no_open: bool,
        /// With `--json`: also what each paper strategy and its index were worth on each day.
        #[arg(long)]
        daily: bool,
    },
    /// Print one short line of prices for a terminal status bar.
    #[command(after_help = "Example: stockwise statusbar --format tmux")]
    Statusbar {
        /// Status bar to format for (plain text when omitted).
        #[arg(long, value_enum)]
        format: Option<statusbar::StatusbarFormat>,
        /// Show percent changes only, never a price or an amount.
        #[arg(long)]
        pct_only: bool,
        /// Show your holdings as one total value and today's change.
        #[arg(long)]
        portfolio: bool,
        /// With `--portfolio`: the paper account instead of your holdings.
        #[arg(long, requires = "portfolio")]
        paper: bool,
    },
    /// Read your real shares from your broker's file. No login, and no orders.
    #[command(after_help = "Example: stockwise holdings import holdings.xlsx --broker groww")]
    Holdings {
        /// Holdings operation.
        #[command(subcommand)]
        action: holdings::HoldingsCommand,
    },
    /// Show upcoming splits, bonus issues, rights, buybacks, and filing hints.
    ///
    /// Strictly read-only: never adjusts holdings, paper positions, orders, or cash.
    #[command(after_help = "Example: stockwise actions --symbols AAPL,RELIANCE.NS --days 90")]
    Actions {
        /// Comma-separated symbols. Default: deduplicated lots, watchlists, and imported holdings.
        #[arg(long, value_delimiter = ',')]
        symbols: Option<Vec<String>>,
        /// Lookahead window in calendar days.
        #[arg(long, default_value_t = actions::DEFAULT_DAYS)]
        days: u32,
        /// Use only cached data and local `corporate-actions-manual.toml`.
        #[arg(long)]
        offline: bool,
        /// Include past actions and filing hints older than 30 days.
        #[arg(long)]
        include_past: bool,
    },
    /// Download, save and export price history kept on this computer.
    #[command(after_help = "Example: stockwise vault pull AAPL --from 2024-01-01")]
    Vault {
        /// Vault operation.
        #[command(subcommand)]
        action: VaultCommand,
    },
    /// Test a strategy on past prices.
    #[command(
        after_help = "Example: stockwise backtest sma-cross --symbols AAPL --from 2022-01-01"
    )]
    Backtest {
        /// A built-in name such as `sma-cross`, or a `.toml` rule file. Give several to compare them on
        /// the same prices and costs.
        #[arg(required = true)]
        strategy: Vec<String>,
        /// Run walk-forward validation.
        #[arg(long)]
        walkforward: bool,
        /// Cross-validate nearby parameter sets (CPCV): how often the best in-sample set ranks at or below the median out of sample (PBO).
        #[arg(long)]
        cpcv: bool,
        /// Sweep a parameter grid in parallel (e.g. `fast=10,20,30;slow=50,100,200`) with automatic PBO/DSR luck accounting.
        #[arg(long, value_name = "SPEC")]
        grid: Option<String>,
        /// Reject the grid (and flag combos) whose PBO exceeds this threshold in `[0.0, 1.0]`.
        #[arg(long, value_name = "THRESHOLD")]
        max_pbo: Option<f64>,
        /// Number of Monte Carlo bootstrap iterations.
        #[arg(long)]
        monte_carlo: Option<u32>,
        /// Price at which orders fill: the next bar's open (default), or the close of the bar that gave the signal.
        #[arg(long, value_enum)]
        fill: Option<FillPrice>,
        /// What slippage does as orders grow: `square-root` (default) costs more, `fixed` never does and fills every order whole.
        #[arg(long, value_name = "MODEL", value_parser = ["square-root", "fixed"])]
        slippage: Option<String>,
        /// Largest share of a bar's volume that orders may fill. Default: `10%`.
        #[arg(long, value_name = "PERCENT")]
        max_volume: Option<String>,
        /// Leave orders unfilled on days when an Indian share was locked at its price limit. Off fills them, as older versions did.
        #[arg(long, value_enum, default_value = "on")]
        price_limits: Switch,
        /// Pay dividends in cash on their ex-dates to the shares held, before tax. Off gives the price return alone.
        #[arg(long, value_enum, default_value = "on")]
        dividends: Switch,
        /// Size of each buy, instead of the strategy's own: a share of the account (`25%`) or a quantity (`10`).
        #[arg(long)]
        size: Option<String>,
        /// Starting cash in the currency of the symbols, such as `500000`. Default: `[paper] cash` of your settings, else 100000.
        #[arg(long, value_name = "AMOUNT", value_parser = parse_cash)]
        cash: Option<Decimal>,
        /// Symbols to test, comma separated.
        #[arg(long, value_delimiter = ',')]
        symbols: Option<Vec<String>>,
        /// Test the symbols in this text file: one on each line, or several with commas.
        #[arg(long, value_name = "LIST", conflicts_with = "symbols")]
        file: Option<PathBuf>,
        /// First day to test (`YYYY-MM-DD`). Default: every saved bar, or on a first
        /// download the last 5 years (`1d` and `1w`), 7 days (`1m`) or 29 days (`5m` to `1h`).
        #[arg(long)]
        from: Option<String>,
        /// Last day to test (`YYYY-MM-DD`).
        #[arg(long)]
        to: Option<String>,
        /// Bar size: `1m`, `5m`, `15m`, `30m`, `1h`, `1d` or `1w`.
        #[arg(long, default_value = "1d")]
        resolution: String,
        /// Also save the result as one self-contained HTML page.
        #[arg(long, value_name = "FILE")]
        report: Option<PathBuf>,
        /// Let `--report` replace a file that StockWise did not write.
        #[arg(long, requires = "report")]
        force: bool,
        /// Use an exchange's official daily files (Indian shares), adjusted for splits
        /// and bonuses. Default: the keyless feed for the symbol.
        #[arg(long, value_enum, hide = !ENABLED)]
        source: Option<bhavcopy::Source>,
        /// Test on the prices you loaded with `vault import`. Downloaded ones are not used.
        #[arg(long, conflicts_with = "source")]
        own_prices: bool,
    },
    /// Show the backtests you have made, newest first, with the command to run each one again.
    ///
    /// Each new backtest counts them, because the best of many tries looks good by luck.
    #[command(after_help = "Example: stockwise tested --symbols AAPL")]
    Tested(tested::TestedArgs),
    /// See what your rule says about each share today.
    #[command(after_help = "Example: stockwise signal check sma-cross --symbols AAPL,INFY.NS")]
    Signal {
        /// Signal operation.
        #[command(subcommand)]
        action: signals::SignalCommand,
    },
    /// Choose shares, funds and coins from your own lists by your own rule.
    ///
    /// Every screen is saved with its whole list, so that later you can see whether the rule was any good.
    #[command(
        after_help = "Example: stockwise screen check examples/strategies/screen_momentum.toml --file my-list.txt"
    )]
    Screen {
        /// Screen operation.
        #[command(subcommand)]
        action: screens::ScreenCommand,
    },
    /// Run a strategy on live prices with paper money.
    #[command(after_help = "Example: stockwise run sma-cross --symbols AAPL,MSFT")]
    Run {
        /// A built-in name such as `sma-cross`, or a `.toml` rule file.
        #[arg(required_unless_present = "status")]
        strategy: Option<String>,
        /// Trade nothing. Show whether each paper strategy is still alive, or only the one named.
        #[arg(long, conflicts_with_all = [
            "paper", "live", "symbols", "file", "resolution", "size", "yes_live", "once", "wait", "propose", "headless",
        ])]
        status: bool,
        /// Trade with paper money (the default).
        #[arg(long, conflicts_with = "live")]
        paper: bool,
        /// Not available: StockWise does not trade with real money.
        #[arg(long, conflicts_with = "paper")]
        live: bool,
        /// Symbols to trade, such as `AAPL,MSFT`. Default: the ones in stockwise.toml.
        #[arg(long, value_delimiter = ',')]
        symbols: Option<Vec<String>>,
        /// Trade the symbols in this text file: one on each line, or several with commas.
        #[arg(long, value_name = "LIST", conflicts_with = "symbols")]
        file: Option<PathBuf>,
        /// Bar size the strategy decides on, as for `backtest`: `1m`, `5m`, `15m`, `30m`, `1h`, `1d` or `1w`.
        #[arg(long, default_value = "1d")]
        resolution: String,
        /// Size of each buy, instead of the strategy's own: a share of the account (`25%`) or a quantity (`10`).
        #[arg(long)]
        size: Option<String>,
        /// Has no effect, because `--live` is not available.
        #[arg(long)]
        yes_live: bool,
        /// Decide on the finished day, place the orders for the next open and end. Start it once between
        /// each close and the next open, for example with launchd, cron or systemd.
        #[arg(long, conflicts_with = "live")]
        once: bool,
        /// With `--once`: how long to wait for a closing price that is late, or for a connection, such as `0s` or
        /// `10m`. Default: `1h`. Exit code 3 then says that some shares were decided on and others had no price.
        #[arg(long, value_name = "DURATION", requires = "once", value_parser = run::parse_wait)]
        wait: Option<std::time::Duration>,
        /// Stage proposed orders in the local approval queue (`stockwise order queue`) with
        /// estimated broker charges and risk-gate verdicts instead of filling automatically.
        #[arg(long, conflicts_with = "live")]
        propose: bool,
        /// Deprecated: has no effect and will be removed.
        #[arg(long)]
        headless: bool,
    },
    /// Pause a paper strategy: it buys nothing and still sells.
    ///
    /// The waiting purchases of the strategy are cancelled. Sales, stops and other exits go on, so leave `run`
    /// on, or keep starting `run --once`. A basket does not rebalance and keeps its shares. The pause lasts until
    /// `resume`, also over restarts. The kill switch and your limits count as before.
    #[command(after_help = "Example: stockwise pause sma-cross")]
    Pause {
        /// The strategy as given to `run`: a built-in name, a `.toml` rule file or the name in it.
        strategy: String,
    },
    /// Let a paused paper strategy buy again.
    #[command(after_help = "Example: stockwise resume sma-cross")]
    Resume {
        /// The strategy as given to `pause`.
        strategy: String,
    },
    /// Show how far a paper `run` has drifted from its backtest.
    ///
    /// Tests a strategy that `run` has traded again on the same days, with the same symbols and settings,
    /// and lists the trades that only one of them made. It only reads the paper account. If `run` traded
    /// the strategy with several settings, the last ones count; the options pick others.
    ///
    /// To compare several strategies with each other, give them all to `backtest`.
    #[command(after_help = "Example: stockwise compare sma-cross --symbols AAPL,MSFT")]
    Compare {
        /// The strategy as given to `run`: a built-in name, a `.toml` rule file or the name in it.
        strategy: String,
        /// The symbols `run` traded, comma separated.
        #[arg(long, value_delimiter = ',')]
        symbols: Option<Vec<String>>,
        /// The bar size of `run`, such as `1d` or `1h`.
        #[arg(long)]
        resolution: Option<String>,
        /// The `--size` given to `run`.
        #[arg(long)]
        size: Option<String>,
        /// Leave out starts of `run` before this day (`YYYY-MM-DD`).
        #[arg(long)]
        from: Option<String>,
    },
    /// Place and review paper orders, checked against your risk limits.
    #[command(after_help = "Example: stockwise order buy AAPL 1 --dry-run")]
    Order {
        /// Order action.
        #[command(subcommand)]
        action: OrderCommand,
    },
    /// Check your alerts once, and set up and test where they are sent.
    #[command(after_help = "Example: stockwise alert test slack")]
    Alert {
        /// Alert operation.
        #[command(subcommand)]
        action: alerts::commands::AlertCommand,
    },
    /// Manage broker and exchange connections. Those to brokers are experimental.
    ///
    /// No broker connection has been checked against a real account yet, so it can change or go away in
    /// any release.
    #[command(after_help = "Example: stockwise venue ls")]
    Venue {
        /// Venue operation.
        #[command(subcommand)]
        action: VenueCommand,
    },
    /// Serve StockWise to AI assistants (Model Context Protocol).
    #[command(after_help = "Example: stockwise mcp")]
    Mcp {
        /// How assistants connect: `stdio` or `http`.
        #[arg(long, default_value = "stdio")]
        transport: String,
        /// Port for `--transport http`.
        #[arg(long)]
        port: Option<u16>,
        /// Offer no tool that changes the paper account or prepares an order.
        #[arg(long)]
        read_only: bool,
    },
    /// Change the watchlists of the desk: create, add to, remove from, rename, move and delete them.
    ///
    /// The `[[groups]]` of your settings file are where they start. The first change saves every list in
    /// `watchlists.json` in the data folder, which then decides them; the settings file is never changed. An
    /// open desk shows a change within seconds, also one made by an AI app.
    #[command(after_help = "Example: stockwise watchlist add bse-smallcaps SHILCTECH.BO NETWEB.BO")]
    Watchlist {
        /// What to do.
        #[command(subcommand)]
        action: watchlist::WatchlistCommand,
    },
    /// Show where the paper account, saved prices and settings are.
    #[command(after_help = "Example: stockwise folder")]
    Folder {
        /// What to do with them. Default: show where they are.
        #[command(subcommand)]
        action: Option<data_copy::FolderCommand>,
    },
    /// Add StockWise to an AI assistant on this computer.
    #[command(after_help = "Example: stockwise connect claude-desktop")]
    Connect {
        /// Assistant to set up (e.g. `cursor`, `claude-desktop`).
        client: Option<String>,
        /// List the supported assistants without changing any file.
        #[arg(long)]
        list: bool,
        /// Let the assistant only read: it gets no tool that changes the paper account or prepares an order.
        #[arg(long, requires = "client", conflicts_with = "list")]
        read_only: bool,
    },
}

/// Vault management subcommands.
#[derive(Debug, Clone, Subcommand)]
pub enum VaultCommand {
    /// Download daily or minute price history; a second run fetches only what is missing.
    #[command(after_help = "Example: stockwise vault pull INFY.NS --from 2024-01-01")]
    Pull {
        /// Symbol to download.
        #[arg(required_unless_present_any = ["market", "file"])]
        symbol: Option<String>,
        /// Download the symbols in this text file: one on each line, or several with commas.
        #[arg(long, value_name = "LIST", conflicts_with_all = ["symbol", "source", "market"])]
        file: Option<PathBuf>,
        /// Take the symbol from an exchange's official daily files instead of the
        /// default feed. The files are kept in the vault and never downloaded twice.
        #[arg(long, value_enum, hide = !ENABLED)]
        source: Option<bhavcopy::Source>,
        /// Load every share of an exchange from its official daily files.
        #[arg(long, value_enum, hide = !ENABLED, conflicts_with_all = ["symbol", "source"])]
        market: Option<bhavcopy::Source>,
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
    /// Save live prices as they arrive.
    #[command(after_help = "Example: stockwise vault record AAPL --duration-secs 60")]
    Record {
        /// Symbols to record.
        symbols: Vec<String>,
        /// Optional recording duration in seconds.
        #[arg(long)]
        duration_secs: Option<u64>,
    },
    /// Load daily or one-minute bars from your own CSV file, to test on with `--own-prices`.
    ///
    /// The first line names the columns: date, open, high, low, close and volume, in any order. A
    /// file from `vault export` works as it is. Your prices are kept apart from downloaded ones.
    #[command(after_help = "Example: stockwise vault import AAPL aapl.csv --split-adjusted yes")]
    Import {
        /// Symbol the prices are of.
        symbol: String,
        /// The CSV file.
        file: PathBuf,
        /// Whether the prices are already adjusted for splits. A file from `vault export` is.
        #[arg(long, value_enum)]
        split_adjusted: YesNo,
        /// What the prices are in, such as `GBP` or `GBp` (pence). Needed when the symbol leaves
        /// it open.
        #[arg(long, value_name = "CODE")]
        currency: Option<String>,
        /// Bar size: `1d` or `1m`.
        #[arg(long, default_value = "1d")]
        resolution: String,
        /// Use this file instead of the one you loaded before for this symbol and bar size.
        #[arg(long)]
        replace: bool,
    },
    /// List the saved price history.
    #[command(after_help = "Example: stockwise vault ls")]
    Ls {
        /// List the prices from your own files instead.
        #[arg(long)]
        own: bool,
    },
    /// Check that saved history files are not damaged.
    #[command(after_help = "Example: stockwise vault verify --symbol AAPL")]
    Verify {
        /// Optional symbol filter.
        #[arg(long)]
        symbol: Option<String>,
        /// Check the prices from your own files instead.
        #[arg(long)]
        own: bool,
    },
    /// Look for missing days and odd jumps in the saved daily prices.
    ///
    /// `vault verify` tells whether the files are damaged. This tells whether what is in them is
    /// complete: days on which others of the same market traded, jumps like those of a split, days
    /// without volume, and prices that end early. It downloads nothing and changes nothing.
    #[command(after_help = "Example: stockwise vault check INFY.NS")]
    Check(vault_check::CheckArgs),
    /// Write saved history to a CSV or JSON file.
    #[command(after_help = "Example: stockwise vault export AAPL --out aapl.csv")]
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
    /// Buy with paper money, or preview the cost.
    #[command(after_help = "Example: stockwise order buy INFY.NS 10 --limit 1100 --dry-run")]
    Buy {
        /// Symbol to buy.
        symbol: String,
        /// How many units, such as `10` or `0.5`.
        qty: String,
        /// Worst price you accept. Without it the order is at market.
        #[arg(long)]
        limit: Option<String>,
        /// Wait until the price is at this one or higher, then buy. With `--limit` you pay no more than
        /// that. It waits until you cancel it.
        #[arg(long)]
        stop: Option<String>,
        /// Why you place it, for yourself. `order status` and `order trades` show it again.
        #[arg(long, value_name = "TEXT")]
        note: Option<String>,
        /// Show the cost without placing the order.
        #[arg(long)]
        dry_run: bool,
        /// Use intraday instead of delivery charges (Indian symbols, orders that fill at once).
        #[arg(long)]
        intraday: bool,
    },
    /// Sell with paper money. Selling more than you hold goes short.
    #[command(after_help = "Example: stockwise order sell AAPL 1 --dry-run")]
    Sell {
        /// Symbol to sell.
        symbol: String,
        /// How many units, such as `10` or `0.5`.
        qty: String,
        /// Worst price you accept. Without it the order is at market.
        #[arg(long)]
        limit: Option<String>,
        /// Wait until the price is at this one or lower, then sell: a stop loss. With `--limit` it sells
        /// for no less than that, and may not sell at all. It waits until you cancel it.
        #[arg(long)]
        stop: Option<String>,
        /// Why you place it, for yourself. `order status` and `order trades` show it again.
        #[arg(long, value_name = "TEXT")]
        note: Option<String>,
        /// Show the cost without placing the order.
        #[arg(long)]
        dry_run: bool,
        /// Use intraday instead of delivery charges (Indian symbols, orders that fill at once).
        #[arg(long)]
        intraday: bool,
    },
    /// Cancel a waiting order by its ID.
    #[command(after_help = "Example: stockwise order cancel cli-1700000000000000000")]
    Cancel {
        /// ID printed when the order was placed.
        order_id: String,
    },
    /// Show your recent paper fills.
    #[command(after_help = "Example: stockwise order status")]
    Status {
        /// Optional order identifier filter.
        #[arg(long)]
        order_id: Option<String>,
    },
    /// Show your paper cash and holdings.
    #[command(after_help = "Example: stockwise order positions")]
    Positions,
    /// Write a note on a paper order, or change it. An empty text takes it away.
    #[command(after_help = "Example: stockwise order note cli-1700000000000000000 breakout")]
    Note {
        /// ID of the order, as `order status` shows it.
        order_id: String,
        /// Your own words, at most 500 characters. No alert has them, but an AI app that you connected can
        /// read them.
        text: String,
    },
    /// List every paper trade with what it earned after charges. Only reads.
    #[command(
        after_help = "Example: stockwise order trades --strategy sma-cross --from 2027-01-04"
    )]
    Trades {
        /// Only those of this strategy, by the name that `run` was started with.
        #[arg(long)]
        strategy: Option<String>,
        /// Only these symbols, comma-separated.
        #[arg(long, value_delimiter = ',')]
        symbols: Vec<String>,
        /// Only trades that ended on this day or later (`YYYY-MM-DD`). An open one counts by its first day.
        #[arg(long)]
        from: Option<String>,
        /// Only trades that ended on this day or earlier (`YYYY-MM-DD`). An open one counts by its first day.
        #[arg(long)]
        to: Option<String>,
    },
    /// Accept that a share you traded before is quoted in another currency now.
    #[command(after_help = "Example: stockwise order currency VOD.L GBp")]
    Currency {
        /// Symbol of the share.
        symbol: String,
        /// What the price feed quotes it in now, as the refused order said, such as `GBp` for pence.
        code: String,
    },
    /// Move a share to its new symbol, in the paper account and your imported holdings.
    ///
    /// Shows what is booked under the old symbol and changes it only after you agree. Prices, cash and
    /// quantities stay as they are.
    #[command(after_help = "Example: stockwise order rename ZOMATO.NS ETERNAL.NS")]
    Rename {
        /// Symbol until now.
        old: String,
        /// Symbol the same share has now.
        new: String,
        /// Rename without asking.
        #[arg(long)]
        yes: bool,
    },
    /// Paper accounts of their own, so that each strategy can have its own money.
    #[command(after_help = "Example: stockwise order account new trend")]
    Account {
        /// Account operation.
        #[command(subcommand)]
        action: account::AccountCommand,
    },
    /// Check an order from Zerodha's Kite CLI before you send it. Sends nothing.
    ///
    /// Pipe the order in without `--confirm`: `kite --json orders place ... | stockwise order check`.
    #[command(after_help = "Example: stockwise order check")]
    Check,
    /// Inspect, approve, or reject staged proposals from `stockwise run --propose`.
    #[command(after_help = "Example: stockwise order queue list --status pending")]
    Queue {
        /// Queue operation.
        #[command(subcommand)]
        action: queue::QueueCommand,
    },
    /// Send an order that an AI app prepared to your Alpaca practice account (no real money).
    ///
    /// Shows the order and your account, then asks you to type a code. Without an ID it lists the
    /// waiting orders. Needs `alpaca = true` under `[practice_orders]` in the settings file.
    #[command(after_help = "Example: stockwise order confirm")]
    Confirm {
        /// ID that the AI app gave you.
        id: Option<String>,
    },
}

/// Venue subcommands.
#[derive(Debug, Clone, Subcommand)]
pub enum VenueCommand {
    /// List supported brokers and exchanges and whether keys are saved.
    #[command(after_help = "Example: stockwise venue ls")]
    Ls,
    /// Save API keys in your system keychain (read from standard input). Brokers are experimental.
    #[command(after_help = "Example: stockwise venue login alpaca")]
    Login {
        /// Venue identifier.
        venue: String,
    },
    /// Show whether keys are saved.
    #[command(after_help = "Example: stockwise venue status alpaca")]
    Status {
        /// Optional venue identifier filter.
        venue: Option<String>,
    },
    /// Check that a connection works. Brokers are experimental.
    #[command(after_help = "Example: stockwise venue test coinbase")]
    Test {
        /// Venue identifier.
        venue: String,
    },
}

/// Check the OS keyring status for every planned open venue without writing anything.
#[must_use]
pub fn list_venues(backend: &dyn SecretBackend, now: DateTime<Utc>) -> Vec<VenueStatus> {
    let backend_name = backend.name();
    let keyring_ok = backend.available().is_ok();
    PLANNED_VENUES
        .iter()
        .map(|v| {
            let mut login = None;
            let status = if !v.auth_required {
                "keyless".to_string()
            } else if !keyring_ok {
                "keyring-unavailable".to_string()
            } else {
                let account = format!("venue:{}", v.id);
                match backend.get(&account) {
                    Ok(Some(secret)) if is_real(&secret) => {
                        login = session::login(v.id, &secret, backend, now);
                        "configured".to_string()
                    }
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
                login: login.map(|l| l.state),
                login_expires_at: login.and_then(|l| l.expires_at),
                quotes: None,
            }
        })
        .collect()
}

/// Say in `statuses` which source `watch`, `statusbar` and `dashboard` take their quotes from.
fn name_quotes(statuses: &mut [VenueStatus], cfg: &WorkspaceConfig, backend: &dyn SecretBackend) {
    let ready = broker::is_ready(cfg, backend);
    for status in statuses {
        status.quotes = match status.id {
            "openalgo" if ready => Some("NSE and BSE shares"),
            "openalgo" if cfg.broker_quotes => Some(
                "nothing yet: it is chosen, and `stockwise venue test openalgo` says what is missing",
            ),
            "keyless_quotes" if ready => Some("everything else, and when openalgo fails"),
            "keyless_quotes" => Some("everything"),
            _ => None,
        };
    }
}

/// [`list_venues`] with the settings in use. Settings that cannot be read do not stop it.
fn venues_now(config: Option<&Path>) -> Vec<VenueStatus> {
    let mut statuses = list_venues(&OsKeyring, Utc::now());
    if let Ok(cfg) = load_config(config) {
        name_quotes(&mut statuses, &cfg, &OsKeyring);
    }
    statuses
}

/// Register a single MCP host or list all 14 supported hosts relative to `home`.
pub fn run_connect_with_home(
    client_id: Option<&str>,
    list: bool,
    home: &Path,
    bin_path: &Path,
    config: Option<&Path>,
    data_dir: Option<&Path>,
    read_only: bool,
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
    let report = register_client(client, bin_path, config, data_dir, read_only)?;
    Ok(vec![report])
}

/// `--portfolio` is about the holdings, so a watch list would be silently ignored.
fn reject_watch_list(cli: &Cli) -> Result<()> {
    if cli.watch.is_some() {
        bail_invalid!("`--portfolio` shows your holdings and cannot be combined with `-w`");
    }
    Ok(())
}

/// Dispatch the parsed CLI command.
pub async fn dispatch(cli: &Cli) -> Result<()> {
    let format = cli.output_format();
    if cli.output_version.is_some() && format == OutputFormat::Human {
        bail_invalid!("`--output-version` is about `--json` and `--csv` output; add one of them");
    }
    // Before anything looks for a file.
    folder::choose(cli.data_dir.as_deref())?;
    account::choose(cli.account.as_deref(), cli.command.as_ref())?;

    // Config- and watchlist-independent commands must work even when `./stockwise.toml`
    // is malformed or `-w` contains an invalid symbol.
    match &cli.command {
        Some(Command::Connect {
            client,
            list,
            read_only,
        }) => {
            let home = folders::user_home()
                .context("cannot determine home directory for `connect` command")?;
            let bin_path = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("stockwise"));
            let config = config::WorkspaceConfig::path_in_use(cli.config.as_deref())
                .context("cannot look for the settings file")?;
            if let Some(path) = &config {
                std::fs::metadata(path)
                    .with_context(|| format!("cannot use settings file {}", path.display()))?;
            }
            let reports = run_connect_with_home(
                client.as_deref(),
                *list,
                &home,
                &bin_path,
                config.as_deref(),
                folders::chosen().map(|(_, folder)| folder),
                *read_only,
            )?;
            return emit_connect_reports(format, &reports);
        }
        Some(Command::Folder { action: None }) => {
            return folder::show(cli.config.as_deref(), format);
        }
        Some(Command::Folder {
            action: Some(action),
        }) => return data_copy::run(action, cli.config.as_deref(), format),
        Some(Command::Venue {
            action: VenueCommand::Ls,
        }) => {
            let statuses = venues_now(cli.config.as_deref());
            return emit_venues(format, &statuses);
        }
        Some(Command::Venue {
            action: VenueCommand::Status { venue },
        }) => {
            if let Some(v) = venue {
                ensure_known_venue(v)?;
            }
            let statuses: Vec<VenueStatus> = venues_now(cli.config.as_deref())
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

    let (cfg, used) = load_config_from(cli.config.as_deref())?;
    let settings_lists = watchlist::settings_lists(&cfg);
    if let Some(Command::Watchlist { action }) = &cli.command {
        return watchlist::execute(&settings_lists, action, format);
    }
    let cfg = watchlist::with_saved(cfg);
    // Orders and limits go only where the user said themselves.
    let used = used.and_then(|path| std::path::absolute(path).ok());
    let own_webhook = cfg.account_webhook(used.as_deref());
    if let Some(Command::Alert { action }) = &cli.command {
        return alerts::commands::run(&cfg, action, own_webhook, format).await;
    }
    let _notifications = alerts::listen(&cfg.notify, own_webhook.clone());
    if format == OutputFormat::Human
        && let Some(heading) = account::heading(cli.command.as_ref())
    {
        println!("{heading}");
    }

    match &cli.command {
        None | Some(Command::Tui { .. }) => {
            let effective_symbols = resolve_symbols(&cfg, cli.watch.as_deref())?;
            if format == OutputFormat::Human {
                let (cfg, _, notes) = holdings::imported(&cfg, false).await?;
                let desk = runtime::Desk {
                    config: cli.config.as_deref(),
                    symbols: &effective_symbols,
                    settings_lists,
                };
                runtime::run_tui(&cfg, desk, notes).await
            } else {
                runtime::run_watch(&cfg, &effective_symbols, false, format, None).await
            }
        }
        Some(Command::Watch {
            portfolio: true,
            paper,
            ..
        }) => {
            reject_watch_list(cli)?;
            if *paper {
                return portfolio::run_watch(&cfg, true, format).await;
            }
            let (cfg, dates, changes) = holdings::imported(&cfg, false).await?;
            portfolio::run_watch(&cfg, false, format).await?;
            for note in dates.into_iter().chain(changes) {
                eprintln!("note: {note}");
            }
            Ok(())
        }
        Some(Command::Statusbar {
            format: bar,
            pct_only,
            portfolio: true,
            paper,
        }) => {
            reject_watch_list(cli)?;
            let cfg = if *paper {
                cfg
            } else {
                let (cfg, _, notes) = holdings::imported(&cfg, false).await?;
                // A bar shows one line, and somebody who types the command sees why it changed.
                if std::io::stderr().is_terminal() {
                    notes.iter().for_each(|note| eprintln!("note: {note}"));
                }
                cfg
            };
            statusbar::run_portfolio(&cfg, *paper, *bar, *pct_only, format).await
        }
        Some(Command::Watch {
            symbols,
            stream,
            alerts,
            notify,
            ..
        }) => {
            let mut cfg = cfg.clone();
            cfg.alerts
                .extend(alerts.iter().map(|when| config::AlertSpec {
                    when: when.clone(),
                    note: None,
                    notify: notify.clone(),
                }));
            let typed = if symbols.is_empty() {
                cli.watch.as_deref().unwrap_or_default()
            } else {
                symbols
            };
            let choose = symbols::chooser(format);
            let (watch_list, choose) = typed_symbols(&cfg, typed, choose).await?;
            runtime::run_watch(&cfg, &watch_list, *stream, format, choose).await
        }
        Some(Command::Statusbar {
            format: bar,
            pct_only,
            ..
        }) => {
            let effective_symbols = resolve_symbols(&cfg, cli.watch.as_deref())?;
            statusbar::run_statusbar(&cfg, &effective_symbols, *bar, *pct_only, format).await
        }
        Some(Command::Holdings { action }) => holdings::run(action, &cfg, format).await,
        Some(Command::Actions {
            symbols,
            days,
            offline,
            include_past,
        }) => {
            actions::run(
                &cfg,
                symbols.as_deref(),
                *days,
                *offline,
                *include_past,
                format,
            )
            .await
        }
        #[cfg(feature = "personal")]
        Some(Command::Ipo { action }) => ipo::run(action, format),
        Some(Command::Vault { action }) => runtime::run_vault(action, format).await,
        Some(Command::Backtest {
            strategy,
            walkforward,
            cpcv,
            grid,
            max_pbo,
            monte_carlo,
            fill,
            slippage,
            max_volume,
            price_limits,
            dividends,
            size,
            cash,
            symbols,
            file,
            from,
            to,
            resolution,
            report,
            force,
            source,
            own_prices,
        }) => {
            let file = SymbolFile::given(file.as_deref())?;
            let typed = symbols.as_deref().or(cli.watch.as_deref());
            let choose = symbols::chooser(format);
            let typed = typed.unwrap_or_default();
            let (watch_list, choose) = if file.is_some() {
                // Nobody is asked about a file: it would ask the same every time.
                (Vec::new(), None)
            } else if *own_prices && !typed.is_empty() {
                let (root, kind) = (paper::vault_dir(), history::time_frame(resolution)?.base());
                let has = |id: &stockwise_types::InstrumentId| own::has(&root, id, kind);
                let settled = symbols::settle_own(typed, &has, choose)?;
                (parse_symbol_list(&settled)?, None)
            } else {
                typed_symbols(&cfg, typed, choose).await?
            };
            let fill_timing = fill.map_or_else(FillTiming::default, FillTiming::from);
            let mut args = report::BacktestArgs {
                strategy: strategy[0].clone(),
                others: strategy[1..].to_vec(),
                walkforward: *walkforward,
                cpcv: *cpcv,
                grid: grid.clone(),
                max_pbo: *max_pbo,
                monte_carlo: *monte_carlo,
                fill_timing,
                fill_model: FillModel::from_options(
                    slippage.as_deref(),
                    max_volume.as_deref(),
                    fill_timing,
                )?
                .with_price_limits(*price_limits == Switch::On),
                dividends: *dividends == Switch::On,
                size: size.clone(),
                cash: *cash,
                query: history::BarQuery {
                    symbols: watch_list,
                    file,
                    from: from.clone(),
                    to: to.clone(),
                    resolution: resolution.clone(),
                    source: *source,
                    own: *own_prices,
                },
                report: report.clone(),
                force: *force,
            };
            loop {
                let tested = runtime::run_backtest(&cfg, &args, format).await;
                let Err(err) = &tested else { return tested };
                if !symbols::replace_unknown(&mut args.query.symbols, err, choose) {
                    return tested;
                }
            }
        }
        Some(Command::Tested(args)) => tested::run(args, cfg.test_log, format),
        Some(Command::Signal { action }) => {
            signals::execute(&cfg, action, own_webhook, format).await
        }
        Some(Command::Screen { action }) => screens::execute(&cfg, action, format).await,
        Some(Command::Run {
            strategy,
            status: true,
            ..
        }) => run_status::show(strategy.as_deref(), format, &cfg.holidays).await,
        Some(Command::Run {
            strategy,
            symbols,
            file,
            resolution,
            size,
            live,
            once,
            wait,
            propose,
            ..
        }) => {
            let strategy = strategy.as_deref().unwrap_or_default();
            cfg.risk
                .validate()
                .context("risk configuration is invalid")?;
            if *live {
                bail_rejected!(
                    "`run --live` does not trade: StockWise does not trade with real money. Run it \
                     without `--live` to use the paper account"
                );
            }
            let running = async {
                let file = SymbolFile::given(file.as_deref())?;
                let list = if let Some(file) = &file {
                    file.announced()
                } else {
                    // It places paper orders, so it suggests and never offers a choice.
                    let typed = symbols.as_deref().or(cli.watch.as_deref());
                    typed_symbols(&cfg, typed.unwrap_or_default(), None)
                        .await?
                        .0
                };
                let ended = run::paper(
                    &cfg,
                    cli.config.as_deref(),
                    strategy,
                    &list,
                    file.as_ref().map(SymbolFile::name),
                    size.as_deref(),
                    resolution,
                    run::Wait::of(*once, *wait),
                    *propose,
                    format,
                )
                .await;
                ended.map_err(|e| SymbolFile::locate_in(file.as_ref(), e))
            };
            let ended = running.await;
            if *once && let Err(e) = &ended {
                run::tell_failure("run --once", strategy, e);
            }
            ended
        }
        Some(Command::Pause { strategy }) => {
            pause::run(strategy, false, cfg.risk.kill_switch_armed, format)
        }
        Some(Command::Resume { strategy }) => {
            pause::run(strategy, true, cfg.risk.kill_switch_armed, format)
        }
        Some(Command::Compare {
            strategy,
            symbols,
            resolution,
            size,
            from,
        }) => {
            let typed = symbols.as_deref().or(cli.watch.as_deref());
            let args = run_compare::Args {
                strategy: strategy.clone(),
                symbols: typed.map(parse_symbol_list).transpose()?,
                resolution: resolution.clone(),
                size: size.clone(),
                from: from.clone(),
                name_only: false,
            };
            run_compare::run(&cfg, &args, format).await
        }
        Some(Command::Order { action }) => match action {
            OrderCommand::Buy {
                symbol,
                qty,
                limit,
                stop,
                note,
                dry_run,
                intraday,
            } => {
                paper::order(
                    &cfg,
                    stockwise_types::Side::Buy,
                    symbol,
                    qty,
                    paper::Terms {
                        limit: limit.as_deref(),
                        stop: stop.as_deref(),
                        note: note.as_deref(),
                    },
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
                stop,
                note,
                dry_run,
                intraday,
            } => {
                paper::order(
                    &cfg,
                    stockwise_types::Side::Sell,
                    symbol,
                    qty,
                    paper::Terms {
                        limit: limit.as_deref(),
                        stop: stop.as_deref(),
                        note: note.as_deref(),
                    },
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
            OrderCommand::Note { order_id, text } => paper::note(order_id, text, format),
            OrderCommand::Trades {
                strategy,
                symbols,
                from,
                to,
            } => {
                let chosen = (strategy.as_deref(), symbols.as_slice());
                let filter = paper_trades::Filter::new(chosen, from.as_deref(), to.as_deref())?;
                paper_trades::show(&filter, format)
            }
            OrderCommand::Currency { symbol, code } => {
                listed::accept(&cfg, symbol, code, format).await
            }
            OrderCommand::Rename { old, new, yes } => {
                rename::run(&cfg, old, new, *yes, format).await
            }
            OrderCommand::Account { action } => account::run(action, &cfg, format),
            OrderCommand::Check => kite_order::run(&cfg, format).await,
            OrderCommand::Queue { action } => queue::execute(&cfg, action, format).await,
            OrderCommand::Confirm { id } => {
                practice_order::run(&cfg, cli.config.as_deref(), id.as_deref(), format).await
            }
        },
        Some(Command::Venue { action }) => match action {
            VenueCommand::Ls | VenueCommand::Status { .. } => {
                unreachable!("handled before loading config")
            }
            VenueCommand::Login { venue } => {
                ensure_known_venue(venue)?;
                runtime::run_venue_login(venue, cli.config.as_deref(), format)
            }
            VenueCommand::Test { venue } => {
                ensure_known_venue(venue)?;
                runtime::run_venue_test(venue, cli.config.as_deref(), format).await
            }
        },
        Some(Command::Report {
            month,
            no_open,
            daily,
        }) => monthly::run(month.as_deref(), !no_open, *daily, &cfg, format).await,
        Some(Command::Dashboard { port, no_open }) => {
            dashboard::run(cli.config.as_deref(), cfg, *port, !no_open, format).await
        }
        Some(Command::Mcp {
            transport,
            port,
            read_only,
        }) => {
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
            let watch = resolve_symbols(&cfg, cli.watch.as_deref())?;
            let config = cli.config.as_deref();
            // Another program on the computer can use HTTP, so it never shows the user's real shares.
            let real = (transport_norm == "stdio").then_some(used).flatten();
            runtime::run_mcp(
                &cfg,
                (config, real),
                &watch,
                settings_lists,
                &transport_norm,
                *port,
                *read_only,
            )
            .await
        }
        Some(Command::Connect { .. } | Command::Folder { .. }) => {
            unreachable!("handled before loading config")
        }
        Some(Command::Alert { .. } | Command::Watchlist { .. }) => {
            unreachable!("handled after loading config")
        }
    }
}

fn load_config(explicit_path: Option<&Path>) -> Result<WorkspaceConfig> {
    Ok(load_config_from(explicit_path)?.0)
}

/// The settings as the paper account in use has them, and the file they were read from, so that nobody has to look
/// for it again.
fn load_config_from(
    explicit_path: Option<&Path>,
) -> Result<(WorkspaceConfig, Option<std::path::PathBuf>)> {
    let (cfg, used) = read_config_from(explicit_path)?;
    Ok((cfg.in_account(account::current().name.as_deref()), used))
}

fn read_config_from(
    explicit_path: Option<&Path>,
) -> Result<(WorkspaceConfig, Option<std::path::PathBuf>)> {
    match explicit_path {
        Some(path) => {
            let cfg = WorkspaceConfig::load_from_path(path)
                .with_context(|| format!("failed to load config {}", path.display()))?;
            Ok((cfg, Some(path.to_path_buf())))
        }
        None => {
            for path in WorkspaceConfig::default_config_paths() {
                match std::fs::symlink_metadata(&path) {
                    Ok(_) => {
                        let cfg = WorkspaceConfig::load_from_path(&path).with_context(|| {
                            format!(
                                "failed to load config {} (legacy v0.8.2 configs are incompatible with v0.9.0; back up/move it or pass `--config <file>`)",
                                path.display()
                            )
                        })?;
                        return Ok((cfg, Some(path)));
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
            Ok((WorkspaceConfig::default(), None))
        }
    }
}

fn parse_symbol_list(raw: &[String]) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(raw.len());
    for item in raw {
        let id = symbols::parse(item)?;
        out.push(id.to_string());
    }
    Ok(out)
}

/// The symbols typed for a command, or those of the settings file. Only about typed ones is a person
/// asked: the settings would bring the same question every time.
async fn typed_symbols<'a>(
    cfg: &WorkspaceConfig,
    typed: &[String],
    choose: symbols::Choose<'a>,
) -> Result<(Vec<String>, symbols::Choose<'a>)> {
    if typed.is_empty() {
        return Ok((resolve_symbols(cfg, None)?, None));
    }
    let settled = symbols::settle(typed, choose).await?;
    Ok((parse_symbol_list(&settled)?, choose))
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
    let mut out =
        String::from("id,market,auth_required,status,backend,login,login_expires_at,quotes\n");
    for s in statuses {
        out.push_str(&format!(
            "{},{},{},{},{},{},{},{}\n",
            csv_escape(s.id),
            csv_escape(s.market),
            s.auth_required,
            csv_escape(&s.status),
            csv_escape(s.backend),
            s.login.map_or("", login_label),
            s.login_expires_at
                .map(|at| at.to_rfc3339_opts(SecondsFormat::Secs, true))
                .unwrap_or_default(),
            csv_escape(s.quotes.unwrap_or_default()),
        ));
    }
    out
}

fn login_label(state: LoginState) -> &'static str {
    match state {
        LoginState::Active => "active",
        LoginState::ExpiringSoon => "expiring_soon",
        LoginState::Expired => "expired",
        LoginState::Unknown => "unknown",
    }
}

fn format_venues_human(statuses: &[VenueStatus]) -> String {
    let row = |cells: [&str; 6]| {
        let [id, market, auth, status, backend, login] = cells;
        let line = format!("{id:<16} {market:<8} {auth:<6} {status:<20} {backend:<26} {login}");
        format!("{}\n", line.trim_end())
    };
    let mut out = row(["VENUE", "MARKET", "AUTH", "STATUS", "BACKEND", "LOGIN"]);
    for s in statuses {
        let login = s.login.map(|state| {
            let expires_at = s.login_expires_at;
            Login { state, expires_at }.to_string()
        });
        out.push_str(&row([
            s.id,
            s.market,
            if s.auth_required { "yes" } else { "no" },
            &s.status,
            s.backend,
            login.as_deref().unwrap_or(""),
        ]));
    }
    for (n, (id, what)) in statuses
        .iter()
        .filter_map(|s| Some((s.id, s.quotes?)))
        .enumerate()
    {
        let start = if n == 0 {
            "\nQuotes in use: "
        } else {
            "               "
        };
        out.push_str(&format!("{start}{id} for {what}\n"));
    }
    if statuses.iter().any(|s| s.login.is_some()) {
        out.push_str(
            "\nThe login state is read from what you saved; the broker was not asked.\n\
             These broker connectors have not been checked against real accounts.\n",
        );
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
            print!("{}", format_venues_human(statuses));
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
                "side,symbol,qty,limit,estimated_notional,status,dry_run,cost_model,currency,fill_price,slippage,fees,exit_fees,breakeven_price,size_cost,stop"
            );
            let costs = preview.costs.as_ref().map_or_else(
                || ",,,,,,,".to_string(),
                |c| {
                    format!(
                        "{},{},{},{},{},{},{},{}",
                        csv_escape(&c.model),
                        c.currency.code(),
                        c.fill_price,
                        c.slippage,
                        c.fees,
                        c.exit_fees,
                        c.breakeven_price.map(|p| p.to_string()).unwrap_or_default(),
                        c.size_cost.map(|c| c.to_string()).unwrap_or_default()
                    )
                },
            );
            println!(
                "{},{},{},{},{},{},{},{costs},{}",
                csv_escape(&preview.side),
                csv_escape(&preview.symbol),
                csv_escape(&preview.qty),
                csv_escape(preview.limit.as_deref().unwrap_or("")),
                csv_escape(preview.estimated_notional.as_deref().unwrap_or("")),
                csv_escape(&preview.status),
                preview.dry_run,
                csv_escape(preview.stop.as_deref().unwrap_or(""))
            );
        }
        OutputFormat::Human => {
            println!(
                "[{}] {} {} {}{}{}",
                preview.status,
                preview.side.to_ascii_uppercase(),
                preview.qty,
                preview.symbol,
                preview
                    .limit
                    .as_deref()
                    .map(|l| format!(" @ {l}"))
                    .unwrap_or_default(),
                (preview.stop.as_deref())
                    .map(|stop| format!(", once the price is at {stop}"))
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
        let size = match c.size_cost {
            Some(size) => format!(
                "{} of it for the size of the order",
                size.round_dp(4).normalize()
            ),
            None => "the size of the order was not checked".into(),
        };
        out.push_str(&format!("  Slippage      : {} {ccy}, {size}\n", c.slippage));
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
    if let Some(note) = &c.note {
        out.push_str(&format!("  Note          : {note}\n"));
    }
    out
}

fn emit_status(format: OutputFormat, status: &CommandStatus) -> Result<()> {
    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(status)?);
        }
        OutputFormat::Csv => {
            println!("command,status,mode,symbols,detail");
            println!(
                "{},{},{},{},{}",
                csv_escape(status.command),
                csv_escape(status.status),
                csv_escape(&status.mode),
                csv_escape(&status.symbols.join(" ")),
                csv_escape(&status.detail),
            );
        }
        OutputFormat::Human => {
            println!(
                "[{} | {} | mode={}] {}",
                status.command, status.status, status.mode, status.detail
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

        let sized = Cli::try_parse_from(["stockwise", "backtest", "breakout", "--size", "25%"]);
        assert!(matches!(
            sized.unwrap().command,
            Some(Command::Backtest { size: Some(size), .. }) if size == "25%"
        ));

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
    fn a_dry_run_in_london_shows_stamp_duty_and_what_it_assumes() {
        use rust_decimal_macros::dec;
        use stockwise_engine::CostModel;
        use stockwise_types::{Currency, InstrumentId, Price, Qty, Side};

        let id: InstrumentId = "VOD.L".parse().unwrap();
        let costs = CostModel::for_instrument(&id)
            .estimate_order(
                Side::Buy,
                Price::try_new(dec!(10)).unwrap(),
                Qty::new(dec!(100)),
                Currency::GBP,
                false,
            )
            .unwrap();
        let shown = format_costs("buy", &costs);
        assert!(shown.contains("Stamp duty  : 5\n"), "{shown}");
        assert!(shown.contains("Note") && shown.contains("ETFs"), "{shown}");
    }

    #[test]
    fn venue_status_shows_which_source_gives_the_quotes() {
        let keyring = MemoryKeyring::new();
        let shown = |settings: &str| {
            let mut statuses = list_venues(&keyring, Utc::now());
            name_quotes(
                &mut statuses,
                &WorkspaceConfig::load_from_str(settings).unwrap(),
                &keyring,
            );
            let text = format_venues_human(&statuses);
            let at = text.find("\nQuotes in use: ").unwrap();
            (
                text[at..].to_string(),
                serde_json::to_value(&statuses).unwrap(),
            )
        };
        let on = "quotes = \"openalgo\"\n[brokers.openalgo]\nurl = \"http://127.0.0.1:5000\"";
        let (text, _) = shown("");
        assert_eq!(text, "\nQuotes in use: keyless_quotes for everything\n");
        // Chosen, but only the free sources answer: without a key, with one that was saved for another
        // address, and without an address.
        let login = |url: &str| format!(r#"{{"api_key":"k","url":"{url}"}}"#);
        let not_ready = |settings: &str| {
            let (text, _) = shown(settings);
            assert!(text.contains("keyless_quotes for everything\n"), "{text}");
            assert!(text.contains("openalgo for nothing yet"), "{text}");
        };
        not_ready(on);
        keyring
            .set("venue:openalgo", &login("https://other.example"))
            .unwrap();
        not_ready(on);
        keyring
            .set("venue:openalgo", &login("http://127.0.0.1:5000"))
            .unwrap();
        not_ready("quotes = \"openalgo\"");
        let (text, json) = shown(on);
        assert!(text.contains("openalgo for NSE and BSE shares\n"), "{text}");
        assert!(text.contains("keyless_quotes for everything else, and when openalgo fails\n"));
        let of = |id: &str| {
            let all = json.as_array().unwrap();
            all.iter().find(|v| v["id"] == id).unwrap()["quotes"].clone()
        };
        assert_eq!(of("openalgo"), "NSE and BSE shares");
        assert!(of("zerodha").is_null());
    }

    #[test]
    fn venue_ls_reports_all_planned_venues_with_keyring_status() {
        let kr = MemoryKeyring::new();
        kr.set("venue:binance", r#"{"key":"k"}"#).unwrap();

        let statuses = list_venues(&kr, Utc::now());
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
                "openalgo",
                "massive",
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
        assert!(
            csv.starts_with(
                "id,market,auth_required,status,backend,login,login_expires_at,quotes\n"
            )
        );
        assert!(csv.contains("binance,crypto,true,configured,in-memory keyring,,,\n"));
        assert!(!format_venues_human(&statuses).contains("real accounts"));
    }

    #[test]
    fn venue_status_reports_the_login_without_showing_the_token() {
        let kr = MemoryKeyring::new();
        // The middle part is {"exp":1798000000}.
        let token = "eyJhbGciOiJIUzI1NiJ9.eyJleHAiOjE3OTgwMDAwMDB9.c2ln";
        kr.set(
            "venue:dhan",
            &format!(r#"{{"client_id":"1","access_token":"{token}"}}"#),
        )
        .unwrap();
        kr.set("venue:upstox", r#"{"access_token":"opaque-token"}"#)
            .unwrap();
        let now = DateTime::from_timestamp(1_797_900_000, 0).unwrap();
        let statuses = list_venues(&kr, now);

        let human = format_venues_human(&statuses);
        assert!(human.contains("active until 23 Dec 2026"), "{human}");
        assert!(human.contains("unknown, no expiry time stored"), "{human}");
        assert!(human.contains("not been checked against real accounts"));
        let csv = format_venues_csv(&statuses);
        assert!(
            csv.contains("dhan,in,true,configured,in-memory keyring,active,2026-12-"),
            "{csv}"
        );
        assert!(csv.contains("upstox,in,true,configured,in-memory keyring,unknown,,\n"));
        let json = serde_json::to_value(&statuses).unwrap();
        let row = |id: &str| {
            let rows = json.as_array().unwrap();
            rows.iter().find(|r| r["id"] == id).unwrap().clone()
        };
        assert_eq!(row("dhan")["status"], "configured");
        assert_eq!(row("dhan")["login"], "active");
        assert_eq!(row("upstox")["login"], "unknown");
        assert!(row("alpaca")["login"].is_null());
        for shown in [human, csv, json.to_string()] {
            assert!(!shown.contains("eyJ") && !shown.contains("opaque"));
        }
    }

    #[test]
    fn connect_registers_client_in_isolated_temp_home() {
        let tmp = TempDir::new("connect");
        let bin = PathBuf::from("/usr/local/bin/stockwise");
        let reports =
            run_connect_with_home(Some("cursor"), false, &tmp.0, &bin, None, None, false).unwrap();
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

        let all = run_connect_with_home(None, true, &tmp.0, &bin, None, None, false).unwrap();
        assert_eq!(all.len(), stockwise_mcp::CLIENT_IDS.len());
    }

    #[test]
    fn csv_cells_are_never_formulas() {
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
