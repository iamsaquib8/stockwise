//! Read-only F&O quotes and option chains (`stockwise options`).
//!
//! Fetches contract expiries, option chains, and single futures quotes from a connected broker
//! implementing [`DerivativeFeed`] (currently `openalgo`). Places no orders and saves nothing.

use super::config::WorkspaceConfig;
use super::error::bail_invalid;
use super::openalgo::saved_login;
use super::quotes::utc_time;
use super::{OutputFormat, csv_escape};
use anyhow::{Context, Result};
use chrono::NaiveDate;
use clap::Subcommand;
use serde::Serialize;
use stockwise_types::{AssetClass, ContractQuote, InstrumentId, OptionChain, OptionRight};
use stockwise_venues::brokers::openalgo;
use stockwise_venues::{DerivativeFeed, OsKeyring, SecretBackend, VenueError, openalgo_server_url};

const DEFAULT_VENUE: &str = openalgo::ID;

/// Read-only F&O subcommands.
#[derive(Debug, Clone, Subcommand)]
pub enum OptionsCommand {
    /// List available expiry dates for an Indian F&O underlying.
    #[command(after_help = "Example: stockwise options expiries NIFTY")]
    Expiries {
        /// Underlying symbol (e.g. `NIFTY`, `BANKNIFTY`, `SENSEX`, `RELIANCE.NS`).
        symbol: String,
        /// List futures expiries instead of options expiries.
        #[arg(long)]
        futures: bool,
        /// Connected broker venue to query (default: `openalgo`).
        #[arg(long, default_value = DEFAULT_VENUE)]
        venue: String,
    },
    /// Show the option chain for an underlying and expiry date.
    #[command(
        after_help = "Example: stockwise options chain NIFTY --expiry 2025-12-30 --strikes 5"
    )]
    Chain {
        /// Underlying symbol (e.g. `NIFTY`, `BANKNIFTY`, `SENSEX`, `RELIANCE.NS`).
        symbol: String,
        /// Contract expiry date (`YYYY-MM-DD`).
        #[arg(long)]
        expiry: String,
        /// Number of strikes on each side of ATM to request.
        #[arg(long)]
        strikes: Option<u32>,
        /// Connected broker venue to query (default: `openalgo`).
        #[arg(long, default_value = DEFAULT_VENUE)]
        venue: String,
    },
    /// Show a single futures contract quote for an underlying and expiry date.
    #[command(after_help = "Example: stockwise options future NIFTY --expiry 2025-12-30")]
    Future {
        /// Underlying symbol (e.g. `NIFTY`, `BANKNIFTY`, `SENSEX`, `RELIANCE.NS`).
        symbol: String,
        /// Contract expiry date (`YYYY-MM-DD`).
        #[arg(long)]
        expiry: String,
        /// Connected broker venue to query (default: `openalgo`).
        #[arg(long, default_value = DEFAULT_VENUE)]
        venue: String,
    },
}

/// JSON output for `stockwise options expiries`.
#[derive(Debug, Clone, Serialize)]
pub(super) struct ExpiriesOutput {
    pub source: String,
    pub underlying: String,
    pub instrument_type: String,
    pub expiries: Vec<String>,
}

/// Flattened, exact-decimal contract quote used in JSON output for `chain` and `future`.
#[derive(Debug, Clone, Serialize)]
pub(super) struct ContractQuoteOutput {
    pub symbol: String,
    pub underlying: String,
    pub right: String,
    pub expiry: Option<String>,
    pub strike: Option<String>,
    pub currency: String,
    pub lot_size: String,
    pub tick_size: String,
    pub label: Option<String>,
    pub ltp: Option<String>,
    pub bid: Option<String>,
    pub ask: Option<String>,
    pub spread: Option<String>,
    pub bid_qty: Option<String>,
    pub ask_qty: Option<String>,
    pub open: Option<String>,
    pub high: Option<String>,
    pub low: Option<String>,
    pub prev_close: Option<String>,
    pub volume: Option<String>,
    pub open_interest: Option<String>,
    pub quoted_ts_ns: Option<i64>,
    pub server_ts_ns: Option<i64>,
    pub fetched_ts_ns: i64,
    pub quoted_time: Option<String>,
    pub server_time: Option<String>,
    pub fetched_time: String,
}

impl ContractQuoteOutput {
    fn from_quote(quote: &ContractQuote) -> Self {
        let (right, expiry, strike) = match quote.contract.asset_class {
            AssetClass::Future { expiry } => ("future".to_string(), Some(expiry.to_string()), None),
            AssetClass::OptionContract {
                expiry,
                strike,
                right,
            } => (
                match right {
                    OptionRight::Call => "call",
                    OptionRight::Put => "put",
                }
                .to_string(),
                Some(expiry.to_string()),
                Some(strike.to_string()),
            ),
            _ => ("other".to_string(), None, None),
        };
        Self {
            symbol: quote.contract.id.to_string(),
            underlying: quote.contract.underlying.to_string(),
            right,
            expiry,
            strike,
            currency: quote.contract.quote_currency.code().to_string(),
            lot_size: quote.contract.lot_size.as_decimal().to_string(),
            tick_size: quote.contract.tick_size.to_string(),
            label: quote.contract.label.clone(),
            ltp: quote.ltp.map(|p| p.to_string()),
            bid: quote.bid.map(|p| p.to_string()),
            ask: quote.ask.map(|p| p.to_string()),
            spread: quote.spread().map(|d| d.to_string()),
            bid_qty: quote.bid_qty.map(|q| q.as_decimal().to_string()),
            ask_qty: quote.ask_qty.map(|q| q.as_decimal().to_string()),
            open: quote.open.map(|p| p.to_string()),
            high: quote.high.map(|p| p.to_string()),
            low: quote.low.map(|p| p.to_string()),
            prev_close: quote.prev_close.map(|p| p.to_string()),
            volume: quote.volume.map(|d| d.to_string()),
            open_interest: quote.open_interest.map(|d| d.to_string()),
            quoted_ts_ns: quote.quoted_ts_ns,
            server_ts_ns: quote.server_ts_ns,
            fetched_ts_ns: quote.fetched_ts_ns,
            quoted_time: quote.quoted_ts_ns.map(utc_time),
            server_time: quote.server_ts_ns.map(utc_time),
            fetched_time: utc_time(quote.fetched_ts_ns),
        }
    }
}

/// JSON row for `stockwise options chain`.
#[derive(Debug, Clone, Serialize)]
pub(super) struct ChainRowOutput {
    pub strike: String,
    pub call: Option<ContractQuoteOutput>,
    pub put: Option<ContractQuoteOutput>,
}

/// JSON output for `stockwise options chain`.
#[derive(Debug, Clone, Serialize)]
pub(super) struct ChainOutput {
    pub source: String,
    pub underlying: String,
    pub expiry: String,
    pub underlying_ltp: Option<String>,
    pub underlying_prev_close: Option<String>,
    pub atm_strike: Option<String>,
    pub expiry_ts_ns: Option<i64>,
    pub server_ts_ns: Option<i64>,
    pub fetched_ts_ns: i64,
    pub expiry_time: Option<String>,
    pub server_time: Option<String>,
    pub fetched_time: String,
    pub rows: Vec<ChainRowOutput>,
}

impl ChainOutput {
    fn from_chain(chain: &OptionChain) -> Self {
        let rows = chain
            .rows
            .iter()
            .map(|row| ChainRowOutput {
                strike: row.strike.to_string(),
                call: row.call.as_ref().map(ContractQuoteOutput::from_quote),
                put: row.put.as_ref().map(ContractQuoteOutput::from_quote),
            })
            .collect();
        Self {
            source: chain.source.clone(),
            underlying: chain.underlying.to_string(),
            expiry: chain.expiry.to_string(),
            underlying_ltp: chain.underlying_ltp.map(|p| p.to_string()),
            underlying_prev_close: chain.underlying_prev_close.map(|p| p.to_string()),
            atm_strike: chain.atm_strike.map(|p| p.to_string()),
            expiry_ts_ns: chain.expiry_ts_ns,
            server_ts_ns: chain.server_ts_ns,
            fetched_ts_ns: chain.fetched_ts_ns,
            expiry_time: chain.expiry_ts_ns.map(utc_time),
            server_time: chain.server_ts_ns.map(utc_time),
            fetched_time: utc_time(chain.fetched_ts_ns),
            rows,
        }
    }
}

/// JSON output for `stockwise options future`.
#[derive(Debug, Clone, Serialize)]
pub(super) struct FutureOutput {
    pub source: String,
    #[serde(flatten)]
    pub quote: ContractQuoteOutput,
}

const EXPIRIES_CSV_HEADER: &str = "source,underlying,instrument_type,expiry";
const CONTRACT_CSV_HEADER: &str = "source,underlying,expiry,strike,right,symbol,label,currency,lot_size,tick_size,ltp,bid,ask,spread,bid_qty,ask_qty,open,high,low,prev_close,volume,open_interest,quoted_ts_ns,server_ts_ns,fetched_ts_ns,quoted_time,server_time,fetched_time";

fn opt_str(v: &Option<String>) -> String {
    csv_escape(v.as_deref().unwrap_or(""))
}

fn opt_i64(v: Option<i64>) -> String {
    v.map(|n| n.to_string()).unwrap_or_default()
}

fn contract_csv_row(source: &str, q: &ContractQuoteOutput) -> String {
    [
        csv_escape(source),
        csv_escape(&q.underlying),
        opt_str(&q.expiry),
        opt_str(&q.strike),
        csv_escape(&q.right),
        csv_escape(&q.symbol),
        opt_str(&q.label),
        csv_escape(&q.currency),
        csv_escape(&q.lot_size),
        csv_escape(&q.tick_size),
        opt_str(&q.ltp),
        opt_str(&q.bid),
        opt_str(&q.ask),
        opt_str(&q.spread),
        opt_str(&q.bid_qty),
        opt_str(&q.ask_qty),
        opt_str(&q.open),
        opt_str(&q.high),
        opt_str(&q.low),
        opt_str(&q.prev_close),
        opt_str(&q.volume),
        opt_str(&q.open_interest),
        opt_i64(q.quoted_ts_ns),
        opt_i64(q.server_ts_ns),
        q.fetched_ts_ns.to_string(),
        opt_str(&q.quoted_time),
        opt_str(&q.server_time),
        csv_escape(&q.fetched_time),
    ]
    .join(",")
}

fn dash(v: &Option<String>) -> &str {
    v.as_deref().unwrap_or("-")
}

fn render_expiries(out: &ExpiriesOutput, format: OutputFormat) -> Result<String> {
    Ok(match format {
        OutputFormat::Json => serde_json::to_string_pretty(out)?,
        OutputFormat::Csv => {
            let mut text = format!("{EXPIRIES_CSV_HEADER}\n");
            for expiry in &out.expiries {
                text.push_str(&format!(
                    "{},{},{},{}\n",
                    csv_escape(&out.source),
                    csv_escape(&out.underlying),
                    csv_escape(&out.instrument_type),
                    csv_escape(expiry),
                ));
            }
            text.trim_end_matches('\n').to_string()
        }
        OutputFormat::Human => {
            let mut text = format!(
                "{} {} expiries ({})",
                out.underlying, out.instrument_type, out.source
            );
            if out.expiries.is_empty() {
                text.push_str("\nNo expiries reported.");
            } else {
                for expiry in &out.expiries {
                    text.push_str(&format!("\n{expiry}"));
                }
            }
            text
        }
    })
}

fn render_chain(out: &ChainOutput, format: OutputFormat) -> Result<String> {
    Ok(match format {
        OutputFormat::Json => serde_json::to_string_pretty(out)?,
        OutputFormat::Csv => {
            let mut text = format!("{CONTRACT_CSV_HEADER}\n");
            for row in &out.rows {
                if let Some(call) = &row.call {
                    text.push_str(&contract_csv_row(&out.source, call));
                    text.push('\n');
                }
                if let Some(put) = &row.put {
                    text.push_str(&contract_csv_row(&out.source, put));
                    text.push('\n');
                }
            }
            text.trim_end_matches('\n').to_string()
        }
        OutputFormat::Human => {
            let mut text = format!(
                "{} option chain — expiry {} (source: {})\nUnderlying LTP: {}  Prev Close: {}  ATM: {}\nServer time: {}  Fetched: {}  (per-leg trade time unavailable)",
                out.underlying,
                out.expiry,
                out.source,
                dash(&out.underlying_ltp),
                dash(&out.underlying_prev_close),
                dash(&out.atm_strike),
                dash(&out.server_time),
                out.fetched_time,
            );
            if out.rows.is_empty() {
                text.push_str("\nNo strikes reported.");
                return Ok(text);
            }
            text.push_str(&format!(
                "\n{:>9} {:>9} {:>8} {:>8} {:>8} | {:>10} | {:>8} {:>8} {:>8} {:>9} {:>9}",
                "CE OI",
                "CE VOL",
                "CE BID",
                "CE ASK",
                "CE LTP",
                "STRIKE",
                "PE LTP",
                "PE BID",
                "PE ASK",
                "PE VOL",
                "PE OI",
            ));
            for row in &out.rows {
                let mark = if out.atm_strike.as_deref() == Some(row.strike.as_str()) {
                    "*"
                } else {
                    ""
                };
                let strike_col = format!("{}{mark}", row.strike);
                let c = row.call.as_ref();
                let p = row.put.as_ref();
                fn f(
                    leg: Option<&ContractQuoteOutput>,
                    get: fn(&ContractQuoteOutput) -> &Option<String>,
                ) -> &str {
                    leg.map_or("-", |q| dash(get(q)))
                }
                text.push_str(&format!(
                    "\n{:>9} {:>9} {:>8} {:>8} {:>8} | {:>10} | {:>8} {:>8} {:>8} {:>9} {:>9}",
                    f(c, |q| &q.open_interest),
                    f(c, |q| &q.volume),
                    f(c, |q| &q.bid),
                    f(c, |q| &q.ask),
                    f(c, |q| &q.ltp),
                    strike_col,
                    f(p, |q| &q.ltp),
                    f(p, |q| &q.bid),
                    f(p, |q| &q.ask),
                    f(p, |q| &q.volume),
                    f(p, |q| &q.open_interest),
                ));
            }
            text
        }
    })
}

fn render_future(out: &FutureOutput, format: OutputFormat) -> Result<String> {
    let q = &out.quote;
    Ok(match format {
        OutputFormat::Json => serde_json::to_string_pretty(out)?,
        OutputFormat::Csv => format!(
            "{CONTRACT_CSV_HEADER}\n{}",
            contract_csv_row(&out.source, q)
        ),
        OutputFormat::Human => format!(
            "{} (source: {})\nUnderlying: {}  Expiry: {}  Currency: {}\nLot size: {}  Tick size: {}\nLTP: {}  Bid: {}  Ask: {}  Spread: {}\nOpen: {}  High: {}  Low: {}  Prev close: {}\nVolume: {}  OI: {}\nQuoted time: {}  Fetched: {}",
            q.symbol,
            out.source,
            q.underlying,
            dash(&q.expiry),
            q.currency,
            q.lot_size,
            q.tick_size,
            dash(&q.ltp),
            dash(&q.bid),
            dash(&q.ask),
            dash(&q.spread),
            dash(&q.open),
            dash(&q.high),
            dash(&q.low),
            dash(&q.prev_close),
            dash(&q.volume),
            dash(&q.open_interest),
            dash(&q.quoted_time),
            q.fetched_time,
        ),
    })
}

fn parse_expiry(raw: &str) -> Result<NaiveDate> {
    let trimmed = raw.trim();
    match NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        Ok(date) => Ok(date),
        Err(_) => bail_invalid!("invalid expiry date `{trimmed}`: expected YYYY-MM-DD"),
    }
}

fn parse_symbol(raw: &str) -> Result<InstrumentId> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail_invalid!("underlying symbol cannot be empty");
    }
    trimmed
        .parse::<InstrumentId>()
        .with_context(|| format!("invalid symbol `{trimmed}`"))
}

fn open_feed(
    venue_name: &str,
    cfg: &WorkspaceConfig,
    backend: &dyn SecretBackend,
) -> Result<Box<dyn DerivativeFeed>> {
    let norm = venue_name.trim().to_ascii_lowercase();
    if norm != openalgo::ID {
        bail_invalid!(
            "venue `{venue_name}` does not support read-only F&O quotes and option chains; \
             supported venues: openalgo"
        );
    }
    let Some(raw_url) = &cfg.openalgo_url else {
        bail_invalid!(
            "add your OpenAlgo server to stockwise.toml:\n\n[brokers.openalgo]\nurl = \
             \"http://127.0.0.1:5000\""
        );
    };
    let url = openalgo_server_url(raw_url).map_err(anyhow::Error::from)?;
    let venue = saved_login(&url, backend)?;
    Ok(Box::new(venue))
}

fn format_venue_err(err: VenueError) -> anyhow::Error {
    let message = openalgo::plain(&err);
    anyhow::Error::from(err).context(message)
}

/// Run `stockwise options <subcommand>` and emit output to stdout.
pub async fn run(
    action: &OptionsCommand,
    cfg: &WorkspaceConfig,
    format: OutputFormat,
) -> Result<()> {
    let text = run_with_backend(action, cfg, &OsKeyring, format).await?;
    println!("{text}");
    Ok(())
}

/// Same as [`run`], returning rendered output and taking a pluggable [`SecretBackend`] for tests.
pub(super) async fn run_with_backend(
    action: &OptionsCommand,
    cfg: &WorkspaceConfig,
    backend: &dyn SecretBackend,
    format: OutputFormat,
) -> Result<String> {
    match action {
        OptionsCommand::Expiries {
            symbol,
            futures,
            venue,
        } => {
            let feed = open_feed(venue, cfg, backend)?;
            let id = parse_symbol(symbol)?;
            let resolved =
                stockwise_venues::resolve_fo_underlying(&id).map_err(format_venue_err)?;
            let dates = feed
                .fetch_expiries(&id, *futures)
                .await
                .map_err(format_venue_err)?;
            let out = ExpiriesOutput {
                source: feed.id().to_string(),
                underlying: resolved.underlying.to_string(),
                instrument_type: if *futures { "futures" } else { "options" }.to_string(),
                expiries: dates.into_iter().map(|d| d.to_string()).collect(),
            };
            render_expiries(&out, format)
        }
        OptionsCommand::Chain {
            symbol,
            expiry,
            strikes,
            venue,
        } => {
            if *strikes == Some(0) {
                bail_invalid!("`--strikes` must be greater than zero");
            }
            let expiry_date = parse_expiry(expiry)?;
            let feed = open_feed(venue, cfg, backend)?;
            let id = parse_symbol(symbol)?;
            let chain = feed
                .fetch_option_chain(&id, expiry_date, *strikes)
                .await
                .map_err(format_venue_err)?;
            let out = ChainOutput::from_chain(&chain);
            render_chain(&out, format)
        }
        OptionsCommand::Future {
            symbol,
            expiry,
            venue,
        } => {
            let expiry_date = parse_expiry(expiry)?;
            let feed = open_feed(venue, cfg, backend)?;
            let id = parse_symbol(symbol)?;
            let quote = feed
                .fetch_future_quote(&id, expiry_date)
                .await
                .map_err(format_venue_err)?;
            let out = FutureOutput {
                source: feed.id().to_string(),
                quote: ContractQuoteOutput::from_quote(&quote),
            };
            render_future(&out, format)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use stockwise_venues::{MemoryKeyring, venue_account_key};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn mock_openalgo(replies: BTreeMap<&'static str, Value>) -> (String, MemoryKeyring) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let replies = Arc::new(Mutex::new(replies));
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let replies = replies.clone();
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let path = loop {
                        let mut chunk = [0; 4096];
                        let n = socket.read(&mut chunk).await.unwrap();
                        if n == 0 {
                            return;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        let text = String::from_utf8_lossy(&raw);
                        let Some((head, body)) = text.split_once("\r\n\r\n") else {
                            continue;
                        };
                        let length: usize = head
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")?
                                    .trim()
                                    .parse()
                                    .ok()
                            })
                            .unwrap();
                        if body.len() >= length {
                            let path = head.split_whitespace().nth(1).unwrap();
                            break path.strip_prefix("/api/v1/").unwrap().to_string();
                        }
                    };
                    let payload = replies
                        .lock()
                        .unwrap()
                        .get(path.as_str())
                        .cloned()
                        .unwrap_or_else(|| json!({"status": "error", "message": "unexpected"}));
                    let body = payload.to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                });
            }
        });
        let kr = MemoryKeyring::new();
        kr.set(
            &venue_account_key("openalgo"),
            &json!({"api_key": "test-cli-key", "url": url}).to_string(),
        )
        .unwrap();
        (url, kr)
    }

    #[tokio::test]
    async fn cli_options_commands_render_json_csv_and_human_offline() {
        let mut replies = BTreeMap::new();
        replies.insert(
            "expiry",
            json!({"status": "success", "data": ["30-DEC-25", "27-JAN-26"]}),
        );
        replies.insert(
            "optionchain",
            json!({
                "status": "success",
                "underlying": "NIFTY",
                "underlying_exchange": "NSE_INDEX",
                "underlying_ltp": "26215.55",
                "underlying_prev_close": "26150.30",
                "expiry_date": "30DEC25",
                "expiry_ts": 1767087000,
                "server_ts": 1766115900,
                "atm_strike": "26200.00",
                "chain": [{
                    "strike": "26200.00",
                    "ce": {
                        "symbol": "NIFTY30DEC2526200CE",
                        "label": "ATM",
                        "ltp": "120.35",
                        "bid": "120.20",
                        "ask": "120.50",
                        "bid_qty": 130,
                        "ask_qty": 65,
                        "open": "115.00",
                        "high": "130.00",
                        "low": "110.00",
                        "prev_close": "118.00",
                        "volume": 5000,
                        "oi": 12000,
                        "lotsize": 65,
                        "tick_size": "0.05"
                    },
                    "pe": null
                }]
            }),
        );
        replies.insert(
            "symbol",
            json!({
                "status": "success",
                "data": {
                    "symbol": "NIFTY30DEC25FUT",
                    "exchange": "NFO",
                    "instrumenttype": "FUT",
                    "expiry": "30-DEC-25",
                    "lotsize": 65,
                    "tick_size": "0.10"
                }
            }),
        );
        replies.insert(
            "quotes",
            json!({
                "status": "success",
                "data": {
                    "ltp": "26310.75",
                    "bid": "26310.00",
                    "ask": "26311.50",
                    "open": "26200.00",
                    "high": "26350.00",
                    "low": "26150.00",
                    "prev_close": "26180.00",
                    "volume": 9000,
                    "oi": 45000
                }
            }),
        );

        let (url, kr) = mock_openalgo(replies).await;
        let cfg = WorkspaceConfig {
            openalgo_url: Some(url),
            ..WorkspaceConfig::default()
        };

        let exp_cmd = OptionsCommand::Expiries {
            symbol: "NIFTY".into(),
            futures: false,
            venue: "openalgo".into(),
        };
        let exp_json: Value = serde_json::from_str(
            &run_with_backend(&exp_cmd, &cfg, &kr, OutputFormat::Json)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(exp_json["expiries"], json!(["2025-12-30", "2026-01-27"]));
        let exp_csv = run_with_backend(&exp_cmd, &cfg, &kr, OutputFormat::Csv)
            .await
            .unwrap();
        assert_eq!(exp_csv.lines().count(), 3);
        let exp_human = run_with_backend(&exp_cmd, &cfg, &kr, OutputFormat::Human)
            .await
            .unwrap();
        assert!(exp_human.contains("2025-12-30"));

        let chain_cmd = OptionsCommand::Chain {
            symbol: "NIFTY".into(),
            expiry: "2025-12-30".into(),
            strikes: Some(1),
            venue: "openalgo".into(),
        };
        let chain_json: Value = serde_json::from_str(
            &run_with_backend(&chain_cmd, &cfg, &kr, OutputFormat::Json)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(chain_json["rows"][0]["call"]["ltp"], "120.35");
        assert!(chain_json["rows"][0]["call"]["quoted_ts_ns"].is_null());
        assert_eq!(
            chain_json["rows"][0]["call"]["server_ts_ns"],
            1_766_115_900_000_000_000_i64
        );
        let chain_csv = run_with_backend(&chain_cmd, &cfg, &kr, OutputFormat::Csv)
            .await
            .unwrap();
        let mut chain_lines = chain_csv.lines();
        assert_eq!(
            chain_lines.next().unwrap().split(',').count(),
            chain_lines.next().unwrap().split(',').count()
        );
        let chain_human = run_with_backend(&chain_cmd, &cfg, &kr, OutputFormat::Human)
            .await
            .unwrap();
        assert!(chain_human.contains("per-leg trade time unavailable"));
        assert!(chain_human.contains("26200.00*"));

        let fut_cmd = OptionsCommand::Future {
            symbol: "NIFTY".into(),
            expiry: "2025-12-30".into(),
            venue: "openalgo".into(),
        };
        let fut_json: Value = serde_json::from_str(
            &run_with_backend(&fut_cmd, &cfg, &kr, OutputFormat::Json)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(fut_json["symbol"], "NFO:NIFTY30DEC25FUT");
        assert_eq!(fut_json["ltp"], "26310.75");
        assert!(fut_json["quoted_ts_ns"].is_null());
        let fut_csv = run_with_backend(&fut_cmd, &cfg, &kr, OutputFormat::Csv)
            .await
            .unwrap();
        assert_eq!(fut_csv.lines().count(), 2);
        let fut_human = run_with_backend(&fut_cmd, &cfg, &kr, OutputFormat::Human)
            .await
            .unwrap();
        assert!(fut_human.contains("Quoted time: -"));
    }

    #[tokio::test]
    async fn cli_options_rejects_bad_venue_expiry_strikes_and_missing_config() {
        let kr = MemoryKeyring::new();
        let cfg = WorkspaceConfig::default();

        let bad_venue = OptionsCommand::Expiries {
            symbol: "NIFTY".into(),
            futures: false,
            venue: "zerodha".into(),
        };
        let err = run_with_backend(&bad_venue, &cfg, &kr, OutputFormat::Json)
            .await
            .unwrap_err();
        assert!(crate::cli::error::json_error(&err).contains(r#""code":"invalid_input""#));

        let bad_expiry = OptionsCommand::Chain {
            symbol: "NIFTY".into(),
            expiry: "30-12-2025".into(),
            strikes: None,
            venue: "openalgo".into(),
        };
        let err = run_with_backend(&bad_expiry, &cfg, &kr, OutputFormat::Json)
            .await
            .unwrap_err();
        assert!(crate::cli::error::json_error(&err).contains(r#""code":"invalid_input""#));

        let zero_strikes = OptionsCommand::Chain {
            symbol: "NIFTY".into(),
            expiry: "2025-12-30".into(),
            strikes: Some(0),
            venue: "openalgo".into(),
        };
        let err = run_with_backend(&zero_strikes, &cfg, &kr, OutputFormat::Json)
            .await
            .unwrap_err();
        assert!(crate::cli::error::json_error(&err).contains(r#""code":"invalid_input""#));

        let missing_cfg = OptionsCommand::Future {
            symbol: "NIFTY".into(),
            expiry: "2025-12-30".into(),
            venue: "openalgo".into(),
        };
        let err = run_with_backend(&missing_cfg, &cfg, &kr, OutputFormat::Json)
            .await
            .unwrap_err();
        assert!(crate::cli::error::json_error(&err).contains(r#""code":"invalid_input""#));
    }
}
