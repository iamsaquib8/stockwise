//! End-to-end runtime handlers wiring `stockwise-vault`, `stockwise-venues`, and
//! `stockwise-engine` into the 9-command StockWise CLI.

use crate::cli::config::WorkspaceConfig;
use crate::cli::error::bail_invalid;
use crate::cli::history;
use crate::cli::record;
use crate::cli::symbols;
use crate::cli::{OutputFormat, VaultCommand, csv_escape, output, paper};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use rust_decimal_macros::dec;
use serde::Serialize;
use std::io::Read;
use std::time::Duration;
use stockwise_engine::{
    CostModel, CpcvReport, CpcvTrial, EngineError, FillTiming, LiveOrderRouter, MonteCarloSummary,
    ReplayConfig, ReplayResult, WalkForwardReport, monte_carlo_bootstrap, resolve_strategy_spec,
    run_cpcv, run_replay, run_walk_forward,
};
use stockwise_types::{
    Currency, ExecutionEvent, InstrumentId, MarketEvent, Money, OrderIntent, Position, Qty,
};
use stockwise_vault::{SegmentKind, SegmentMeta, Vault, VerifyResult};
use stockwise_venues::{
    ExecutionVenue, KeylessRouter, MarketFeed, OsKeyring, SecretBackend, build_venue_catalog,
    ensure_supported, open_execution_venue, quote_currency_known, venue_account_key,
};

/// Live quote row returned by `stockwise watch`.
#[derive(Debug, Clone, Serialize)]
pub struct QuoteRow {
    pub symbol: String,
    pub venue: String,
    pub last: String,
    pub bid: Option<String>,
    pub ask: Option<String>,
    pub spread: Option<String>,
    pub size: String,
    pub ts_ns: i64,
}

/// Combined backtest report returned by `stockwise backtest`.
#[derive(Debug, Clone, Serialize)]
pub struct BacktestOutput {
    pub symbol: String,
    pub bars: usize,
    pub result: ReplayResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub walk_forward: Option<WalkForwardReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monte_carlo: Option<MonteCarloSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpcv: Option<CpcvReport>,
}

/// Bridge any `stockwise_venues::ExecutionVenue` into `stockwise_engine::LiveOrderRouter`.
pub struct VenueRouterAdapter {
    inner: Box<dyn ExecutionVenue>,
}

impl VenueRouterAdapter {
    pub fn new(inner: Box<dyn ExecutionVenue>) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl LiveOrderRouter for VenueRouterAdapter {
    fn venue_id(&self) -> &str {
        self.inner.id()
    }

    async fn submit(&self, intent: &OrderIntent) -> Result<ExecutionEvent, EngineError> {
        self.inner
            .submit(intent)
            .await
            .map_err(|e| EngineError::VenueError(e.to_string()))
    }

    async fn cancel(
        &self,
        client_order_id: &str,
        _instrument: &InstrumentId,
    ) -> Result<ExecutionEvent, EngineError> {
        self.inner
            .cancel(client_order_id)
            .await
            .map_err(|e| EngineError::VenueError(e.to_string()))
    }

    async fn positions(&self) -> Result<Vec<Position>, EngineError> {
        self.inner
            .positions()
            .await
            .map_err(|e| EngineError::VenueError(e.to_string()))
    }

    async fn balances(&self) -> Result<Vec<Money>, EngineError> {
        self.inner
            .balances()
            .await
            .map_err(|e| EngineError::VenueError(e.to_string()))
    }
}

pub(super) fn default_symbols_or_fallback(symbols: &[String]) -> Vec<String> {
    if symbols.is_empty() {
        vec![
            "BTC-USD".into(),
            "ETH-USD".into(),
            "AAPL".into(),
            "NVDA".into(),
            "RELIANCE.NS".into(),
        ]
    } else {
        symbols.to_vec()
    }
}

pub(super) fn default_backtest_symbols_or_fallback(symbols: &[String]) -> Vec<String> {
    if symbols.is_empty() {
        // Homogeneous default basket so single-cost-model replay works out of the box.
        vec!["AAPL".into(), "NVDA".into()]
    } else {
        symbols.to_vec()
    }
}

pub(super) fn parse_ids(symbols: &[String]) -> Result<Vec<InstrumentId>> {
    symbols
        .iter()
        .map(|s| {
            s.parse::<InstrumentId>()
                .with_context(|| format!("invalid symbol `{s}`"))
        })
        .collect()
}

fn cost_model_for(instrument: &InstrumentId) -> CostModel {
    CostModel::for_instrument(instrument)
}

/// Execute `stockwise watch [SYMBOLS...] [--stream]`.
pub async fn run_watch(
    cfg: &WorkspaceConfig,
    symbols: &[String],
    stream: bool,
    format: OutputFormat,
) -> Result<()> {
    let list = default_symbols_or_fallback(symbols);
    let ids = parse_ids(&list)?;
    let router = KeylessRouter::new().context("failed to initialize keyless feed router")?;
    if stream {
        let interval = Duration::from_millis(cfg.refresh_ms.max(250));
        return record::watch_stream(router, &ids, interval, format).await;
    }

    let mut rows = Vec::with_capacity(ids.len());
    let mut errors = Vec::new();
    let mut first_error = None;
    for id in &ids {
        match router.fetch_quote(id).await {
            Ok(tick) => rows.push(record::quote_row(id, &tick)),
            Err(err) => {
                let hint = symbols::not_found_hint(id, &err);
                errors.push(format!("{id}: {err}{hint}"));
                first_error.get_or_insert(err);
            }
        }
    }
    // When everything failed, the returned error carries the reasons.
    let all_failed = rows.is_empty();
    let warnings: &[String] = if all_failed { &[] } else { &errors };
    emit_quotes(format, &rows, warnings, true)?;
    match first_error {
        Some(err) if all_failed && errors.len() == 1 => {
            let hint = symbols::not_found_hint(&ids[0], &err);
            Err(err).with_context(|| format!("quote failed for {}{hint}", ids[0]))
        }
        Some(err) if all_failed => {
            Err(err).with_context(|| format!("all quotes failed: {}", errors.join("; ")))
        }
        _ => Ok(()),
    }
}

pub(super) fn emit_quotes(
    format: OutputFormat,
    rows: &[QuoteRow],
    errors: &[String],
    include_csv_header: bool,
) -> Result<()> {
    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(rows)?);
        }
        OutputFormat::Csv => {
            if include_csv_header {
                println!("symbol,venue,last,bid,ask,spread,size,ts_ns");
            }
            for r in rows {
                println!(
                    "{},{},{},{},{},{},{},{}",
                    csv_escape(&r.symbol),
                    csv_escape(&r.venue),
                    csv_escape(&r.last),
                    csv_escape(r.bid.as_deref().unwrap_or("")),
                    csv_escape(r.ask.as_deref().unwrap_or("")),
                    csv_escape(r.spread.as_deref().unwrap_or("")),
                    csv_escape(&r.size),
                    r.ts_ns
                );
            }
        }
        OutputFormat::Human => {
            println!(
                "{:<20} {:<10} {:>14} {:>14} {:>14} {:>12}",
                "SYMBOL", "VENUE", "LAST", "BID", "ASK", "SPREAD"
            );
            for r in rows {
                println!(
                    "{:<20} {:<10} {:>14} {:>14} {:>14} {:>12}",
                    r.symbol,
                    r.venue,
                    r.last,
                    r.bid.as_deref().unwrap_or("-"),
                    r.ask.as_deref().unwrap_or("-"),
                    r.spread.as_deref().unwrap_or("-")
                );
            }
        }
    }
    for e in errors {
        eprintln!("warning: {e}");
    }
    Ok(())
}

/// Execute `stockwise vault <pull|record|ls|verify|export>`.
pub async fn run_vault(action: &VaultCommand, format: OutputFormat) -> Result<()> {
    let vault_dir = Vault::default_dir();
    let vault = Vault::open(&vault_dir)
        .with_context(|| format!("failed to open vault at {}", vault_dir.display()))?;

    match action {
        VaultCommand::Pull {
            symbol,
            resolution,
            from,
            to,
        } => {
            history::pull(
                &vault,
                symbol,
                resolution,
                from.as_deref(),
                to.as_deref(),
                format,
            )
            .await
        }
        VaultCommand::Record {
            symbols,
            duration_secs,
        } => {
            let typed: Vec<String> = symbols.iter().map(|s| symbols::resolve(s)).collect();
            let list = default_symbols_or_fallback(&typed);
            let ids = parse_ids(&list)?;
            ids.iter().try_for_each(ensure_supported)?;
            let duration = Duration::from_secs(duration_secs.unwrap_or(10));
            record::record(&vault, &ids, duration, format).await
        }
        VaultCommand::Ls => {
            let segments = vault.list_segments(None)?;
            emit_segments(
                format,
                &segments,
                &format!("{} segments in {}", segments.len(), vault.root().display()),
            )
        }
        VaultCommand::Verify { symbol } => {
            let filter = symbol
                .as_deref()
                .map(|s| symbols::resolve(s).parse::<InstrumentId>())
                .transpose()
                .context("invalid symbol filter")?;
            let results = vault.verify_all(filter.as_ref())?;
            emit_verify(format, &results)?;
            let failed = results.iter().filter(|r| !r.ok).count();
            if failed > 0 {
                bail!("{failed} vault segment(s) failed integrity verification");
            }
            Ok(())
        }
        VaultCommand::Export {
            symbol,
            format: export_fmt,
            out,
        } => {
            let fmt_norm = output::export_format(format, export_fmt.as_deref())?;
            let id: InstrumentId = symbols::resolve(symbol)
                .parse()
                .with_context(|| format!("invalid symbol `{symbol}`"))?;
            let content = if fmt_norm == "json" {
                vault.export_bars_json(&id, SegmentKind::Bars1d, i64::MIN, i64::MAX)?
            } else {
                vault.export_bars_csv(&id, SegmentKind::Bars1d, i64::MIN, i64::MAX)?
            };
            if let Some(path) = out {
                std::fs::write(path, &content)
                    .with_context(|| format!("failed to write export to {}", path.display()))?;
                eprintln!("exported {id} ({fmt_norm}) to {}", path.display());
            } else {
                print!("{content}");
            }
            Ok(())
        }
    }
}

pub(crate) fn emit_segments(
    format: OutputFormat,
    segments: &[SegmentMeta],
    summary: &str,
) -> Result<()> {
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(segments)?),
        OutputFormat::Csv => {
            println!("instrument,kind,period,records,bytes,crc32,path");
            for s in segments {
                println!(
                    "{},{},{},{},{},0x{:08X},{}",
                    csv_escape(&s.instrument.to_string()),
                    csv_escape(s.kind.as_str()),
                    csv_escape(&s.period),
                    s.record_count,
                    s.byte_len,
                    s.crc32,
                    csv_escape(&s.rel_path)
                );
            }
        }
        OutputFormat::Human => {
            println!("{summary}");
            if !segments.is_empty() {
                println!(
                    "{:<20} {:<8} {:<8} {:>8} {:>10} CRC32",
                    "INSTRUMENT", "KIND", "PERIOD", "RECORDS", "BYTES"
                );
                for s in segments {
                    println!(
                        "{:<20} {:<8} {:<8} {:>8} {:>10} 0x{:08X}",
                        s.instrument, s.kind, s.period, s.record_count, s.byte_len, s.crc32
                    );
                }
            }
        }
    }
    Ok(())
}

fn emit_verify(format: OutputFormat, results: &[VerifyResult]) -> Result<()> {
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(results)?),
        OutputFormat::Csv => {
            println!("instrument,kind,period,ok,error");
            for r in results {
                println!(
                    "{},{},{},{},{}",
                    csv_escape(&r.segment.instrument.to_string()),
                    csv_escape(r.segment.kind.as_str()),
                    csv_escape(&r.segment.period),
                    r.ok,
                    csv_escape(r.error.as_deref().unwrap_or(""))
                );
            }
        }
        OutputFormat::Human => {
            if results.is_empty() {
                println!("no vault segments found");
                return Ok(());
            }
            for r in results {
                let status = if r.ok { "OK" } else { "FAIL" };
                let err = r.error.as_deref().unwrap_or("");
                println!(
                    "[{status}] {} {} {} {err}",
                    r.segment.instrument, r.segment.kind, r.segment.period
                );
            }
        }
    }
    Ok(())
}

/// A replay keeps prices as quoted, so do not name a currency that is only the fallback.
fn currency_label(ids: &[InstrumentId], currency: Currency) -> String {
    if ids.iter().all(quote_currency_known) {
        currency.code().to_string()
    } else {
        "(quote currency)".to_string()
    }
}

fn cpcv_trial_csv_row(report: &BacktestOutput, trial: &CpcvTrial) -> String {
    format!(
        "{},{}{}{},{:.4},{:.4},{}",
        csv_escape(&report.symbol),
        csv_escape(&report.result.strategy),
        // From `bars` to `cpcv_best_dsr`.
        ",".repeat(19),
        csv_escape(&trial.params),
        trial.total_return_pct,
        trial.sharpe,
        trial.fills
    )
}

/// Execute `stockwise backtest <STRATEGY> [--symbols ...] [--walkforward] [--cpcv] [--monte-carlo N] [--fill close|next-open]`.
#[allow(clippy::too_many_arguments)]
pub async fn run_backtest(
    cfg: &WorkspaceConfig,
    strategy_spec: &str,
    walkforward: bool,
    cpcv: bool,
    monte_carlo: Option<u32>,
    query: &history::BarQuery,
    fill_timing: FillTiming,
    format: OutputFormat,
) -> Result<()> {
    let list = default_backtest_symbols_or_fallback(&query.symbols);
    let raw_ids = parse_ids(&list)?;
    // Deduplicate instruments while preserving first-seen order.
    let mut seen = std::collections::BTreeSet::new();
    let ids: Vec<InstrumentId> = raw_ids
        .into_iter()
        .filter(|id| seen.insert(id.clone()))
        .collect();
    let base_currency = ids[0].infer_currency(cfg.currency);
    let base_cost_model = cost_model_for(&ids[0]);
    for id in &ids[1..] {
        let model = cost_model_for(id);
        let ccy = id.infer_currency(cfg.currency);
        if model.name != base_cost_model.name || ccy != base_currency {
            bail_invalid!(
                "cannot mix instruments with different currencies or cost models in one replay (`{}` uses `{}`/{}, `{}` uses `{}`/{}); run separate backtests per market",
                ids[0],
                base_cost_model.name,
                base_currency.code(),
                id,
                model.name,
                ccy.code(),
            );
        }
    }

    let vault = Vault::open(&Vault::default_dir())?;
    let kind = history::bar_kind(&query.resolution)?;
    let (from_ns, to_ns) = history::date_range(query.from.as_deref(), query.to.as_deref())?;
    if kind != SegmentKind::Bars1d {
        eprintln!("warning: annualised ratios (Sharpe, Sortino) assume daily bars, not 1m");
    }
    let router = KeylessRouter::new()?;
    let mut events = Vec::new();
    let mut total_bars = 0usize;
    for id in &ids {
        let bars = history::load_bars(&router, &vault, id, kind, from_ns, to_ns).await?;
        if bars.len() < 5 {
            bail!("insufficient bars for backtest on {id}: got {}", bars.len());
        }
        total_bars += bars.len();
        events.extend(bars.into_iter().map(MarketEvent::Bar));
    }
    // Merge all requested symbol streams deterministically by (open_ts_ns, instrument).
    events.sort_by_key(|e| (e.ts_ns(), e.instrument().to_string()));
    let replay_cfg = ReplayConfig {
        initial_cash: Money::new(paper::DEFAULT_PAPER_CASH, base_currency),
        cost_model: base_cost_model,
        risk_limits: cfg.risk,
        allow_short: false,
        fill_timing,
    };
    let default_qty = Qty::new(dec!(1));
    // Read a strategy file once, so every part of the report describes the same settings.
    let spec = resolve_strategy_spec(strategy_spec, default_qty)
        .with_context(|| format!("failed to load strategy `{strategy_spec}`"))?;
    let mut strat = spec
        .clone()
        .build()
        .with_context(|| format!("failed to load strategy `{strategy_spec}`"))?;
    let result = run_replay(strat.as_mut(), &events, &replay_cfg)
        .with_context(|| format!("backtest replay failed for `{strategy_spec}`"))?;

    let wf = if walkforward {
        if events.len() < 40 {
            bail!(
                "`--walkforward` requires at least 40 bars across selected symbols; got {}",
                events.len()
            );
        }
        let train = (events.len() / 2).max(20);
        let test = (events.len() / 5).max(10);
        Some(run_walk_forward(
            &events,
            train,
            test,
            test,
            &replay_cfg,
            |_| {
                spec.clone()
                    .build()
                    .expect("strategy validated before walk-forward")
            },
        )?)
    } else {
        None
    };

    let mc = monte_carlo.and_then(|iters| {
        let rets = result.period_returns();
        monte_carlo_bootstrap(rets.get(1..)?, iters as usize, 42)
    });

    let cv = if cpcv {
        Some(
            run_cpcv(&spec, &events, &replay_cfg)
                .with_context(|| format!("cross-validation failed for `{strategy_spec}`"))?,
        )
    } else {
        None
    };

    let dedup_symbols: Vec<String> = ids.iter().map(ToString::to_string).collect();
    let report = BacktestOutput {
        symbol: dedup_symbols.join(","),
        bars: total_bars,
        result,
        walk_forward: wf,
        monte_carlo: mc,
        cpcv: cv,
    };

    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        OutputFormat::Csv => {
            println!(
                "symbol,strategy,bars,final_equity,total_return_pct,max_drawdown_pct,sharpe,trades,win_rate,total_fees,wf_folds,wf_oos_avg_pct,mc_p5_pct,mc_p50_pct,mc_p95_pct,cpcv_trials,cpcv_pbo,cpcv_oos_sharpe,cpcv_best_params,cpcv_best_dsr,trial_params,trial_return_pct,trial_sharpe,trial_fills"
            );
            println!(
                "{},{},{},{},{:.4},{:.4},{},{},{},{},{},{},{},{},{},{},,,,",
                csv_escape(&report.symbol),
                csv_escape(&report.result.strategy),
                report.bars,
                report.result.final_equity,
                report.result.total_return_pct,
                report.result.max_drawdown_pct,
                report
                    .result
                    .sharpe
                    .map(|v| format!("{v:.4}"))
                    .unwrap_or_default(),
                report.result.trades,
                report
                    .result
                    .win_rate
                    .map(|v| format!("{v:.4}"))
                    .unwrap_or_default(),
                report.result.total_fees,
                report
                    .walk_forward
                    .as_ref()
                    .map(|w| w.folds.len().to_string())
                    .unwrap_or_default(),
                report
                    .walk_forward
                    .as_ref()
                    .map(|w| format!("{:.4}", w.avg_oos_return_pct))
                    .unwrap_or_default(),
                report
                    .monte_carlo
                    .as_ref()
                    .map(|m| format!("{:.4}", m.return_p5_pct))
                    .unwrap_or_default(),
                report
                    .monte_carlo
                    .as_ref()
                    .map(|m| format!("{:.4}", m.return_p50_pct))
                    .unwrap_or_default(),
                report
                    .monte_carlo
                    .as_ref()
                    .map(|m| format!("{:.4}", m.return_p95_pct))
                    .unwrap_or_default(),
                report.cpcv.as_ref().map_or_else(
                    || ",,,,".to_string(),
                    |c| format!(
                        "{},{:.4},{:.4},{},{}",
                        c.trials.len(),
                        c.pbo.pbo,
                        c.pbo.median_oos_sharpe,
                        csv_escape(&c.best_params),
                        c.best_dsr.map(|v| format!("{v:.4}")).unwrap_or_default()
                    )
                ),
            );
            // One row per parameter set, with the summary columns left empty.
            for t in report.cpcv.iter().flat_map(|c| &c.trials) {
                println!("{}", cpcv_trial_csv_row(&report, t));
            }
        }
        OutputFormat::Human => {
            let r = &report.result;
            let ccy = currency_label(&ids, r.initial_cash.currency);
            println!(
                "Backtest: {} on {} ({} bars)",
                r.strategy, report.symbol, report.bars
            );
            println!("  Initial Cash : {} {ccy}", r.initial_cash.amount);
            println!("  Final Equity : {} {ccy}", r.final_equity);
            println!("  Return       : {:.2}%", r.total_return_pct);
            println!("  Max Drawdown : {:.2}%", r.max_drawdown_pct);
            if let Some(s) = r.sharpe {
                println!("  Sharpe       : {s:.3}");
            }
            if let Some(s) = r.sortino {
                println!("  Sortino      : {s:.3}");
            }
            if let Some(p) = r.psr {
                println!("  PSR          : {:.3}", p);
            }
            println!(
                "  Trades       : {} (wins: {}, fees: {} {ccy})",
                r.trades, r.winning_trades, r.total_fees
            );
            if let Some(w) = &report.walk_forward {
                println!(
                    "  Walk-Forward : {} folds | IS avg {:.2}% | OOS avg {:.2}%",
                    w.folds.len(),
                    w.avg_is_return_pct,
                    w.avg_oos_return_pct
                );
            }
            if let Some(m) = &report.monte_carlo {
                println!(
                    "  Monte Carlo  : {} runs | p5 {:.2}% | p50 {:.2}% | p95 {:.2}%",
                    m.iterations, m.return_p5_pct, m.return_p50_pct, m.return_p95_pct
                );
            }
            if let Some(c) = &report.cpcv {
                println!(
                    "  CPCV         : {} parameter sets | {} splits over {} periods (purge {}, embargo {})",
                    c.trials.len(),
                    c.pbo.n_splits,
                    c.periods,
                    c.purge,
                    c.embargo
                );
                println!(
                    "    Overfitting (PBO)   : in {:.0}% of splits the best in-sample settings ranked at or below the median out of sample",
                    c.pbo.pbo * 100.0
                );
                println!(
                    "    Out-of-sample Sharpe: {:.2} (median across splits)",
                    c.pbo.median_oos_sharpe
                );
                println!(
                    "    Best settings       : {}{}",
                    c.best_params,
                    c.best_dsr
                        .map(|v| format!(" (deflated Sharpe probability {v:.2})"))
                        .unwrap_or_default()
                );
                println!(
                    "    {:<38} {:>9} {:>8} {:>6}",
                    "SETTINGS", "RETURN", "SHARPE*", "FILLS"
                );
                for t in &c.trials {
                    println!(
                        "    {:<38} {:>8.2}% {:>8.2} {:>6}",
                        t.params, t.total_return_pct, t.sharpe, t.fills
                    );
                }
                println!(
                    "    * Leaves out the indicators' warm-up, so it can differ from the Sharpe above"
                );
            }
            println!("  Note         : Rule-based educational simulation. See DISCLAIMER.md.");
        }
    }
    Ok(())
}

/// Execute `stockwise venue login <VENUE>` reading credential JSON from stdin (never argv).
pub fn run_venue_login(venue_id: &str, format: OutputFormat) -> Result<()> {
    let id = venue_id.trim().to_ascii_lowercase();
    let catalog = build_venue_catalog();
    let meta = catalog
        .iter()
        .find(|m| m.id == id)
        .with_context(|| format!("unknown venue `{venue_id}`"))?;
    if !meta.requires_auth {
        println!("venue `{id}` is keyless and requires no login credentials.");
        return Ok(());
    }
    // With `--json`, stderr carries only the error object.
    if format != OutputFormat::Json {
        eprintln!("Paste JSON credentials for `{id}` then press Ctrl+D (stored in OS keyring):");
    }
    let mut buf = String::new();
    std::io::stdin()
        .read_to_string(&mut buf)
        .context("failed reading credentials from stdin")?;
    let trimmed = buf.trim();
    if trimmed.is_empty() {
        bail_invalid!("no credentials provided on stdin");
    }
    serde_json::from_str::<serde_json::Value>(trimmed).context("credentials must be valid JSON")?;
    // Validate venue-specific credential schema offline before overwriting OS keyring.
    if meta.supports_execution {
        let mem = stockwise_venues::MemoryKeyring::new();
        mem.set(&venue_account_key(&id), trimmed)?;
        open_execution_venue(&id, &mem, meta.supports_paper)
            .with_context(|| format!("invalid credential schema for venue `{id}`"))?;
    }
    let kr = OsKeyring;
    kr.available().context("OS keyring unavailable")?;
    kr.set(&venue_account_key(&id), trimmed)
        .context("failed storing credentials in OS keyring")?;
    println!("stored credentials for `{id}` in {}", kr.name());
    Ok(())
}

/// Execute `stockwise venue test <VENUE>` probing real feed/keyring connectivity.
pub async fn run_venue_test(venue_id: &str, format: OutputFormat) -> Result<()> {
    let id = venue_id.trim().to_ascii_lowercase();
    let (ok, detail) = match id.as_str() {
        "keyless_quotes" | "binance" => {
            let sym: InstrumentId = "BINANCE:BTCUSDT".parse()?;
            let router = KeylessRouter::new()?;
            match router.fetch_quote(&sym).await {
                Ok(t) => (true, format!("live quote {sym} = {}", t.last)),
                Err(e) => (false, format!("probe failed: {e}")),
            }
        }
        "coinbase" => {
            let sym: InstrumentId = "COINBASE:BTC-USD".parse()?;
            let router = KeylessRouter::new()?;
            match router.fetch_quote(&sym).await {
                Ok(t) => (true, format!("live quote {sym} = {}", t.last)),
                Err(e) => (false, format!("probe failed: {e}")),
            }
        }
        other => {
            let kr = OsKeyring;
            let supports_paper = build_venue_catalog()
                .iter()
                .any(|m| m.id == other && m.supports_paper);
            match open_execution_venue(other, &kr, supports_paper) {
                Ok(v) => match v.balances().await {
                    Ok(b) => (
                        true,
                        format!("authenticated `{}` ({} balance row(s))", v.id(), b.len()),
                    ),
                    Err(e) => (false, format!("auth check failed for `{}`: {e}", v.id())),
                },
                Err(e) => (false, format!("{e}")),
            }
        }
    };
    let status = crate::cli::CommandStatus {
        command: "venue",
        phase: "phase-4",
        status: if ok { "ok" } else { "error" },
        mode: "paper".to_string(),
        detail,
        symbols: vec![],
    };
    crate::cli::emit_status(format, &status)?;
    if !ok {
        bail!("venue test failed for `{id}`");
    }
    Ok(())
}

/// Launch the interactive tabbed `ratatui` live trading desk (`stockwise` / `stockwise tui`).
pub async fn run_tui(cfg: &WorkspaceConfig, symbols: &[String]) -> Result<()> {
    let list = default_symbols_or_fallback(symbols);
    let ids = parse_ids(&list)?;
    let groups = if cfg.groups.is_empty() || !symbols.is_empty() {
        vec![stockwise_tui::WatchGroupState {
            name: "watch".to_string(),
            symbols: ids,
            rows: Vec::new(),
        }]
    } else {
        cfg.groups
            .iter()
            .map(|g| stockwise_tui::WatchGroupState {
                name: g.name.clone(),
                symbols: g.watch.clone(),
                rows: Vec::new(),
            })
            .collect()
    };
    let state = stockwise_tui::DeskState {
        tab: stockwise_tui::DeskTab::Watchlist,
        active_group: 0,
        groups,
        selected_row: 0,
        sort: stockwise_tui::SortOrder::ChangePct,
        currency: cfg.currency,
        refresh_ms: cfg.refresh_ms,
        kill_switch_armed: cfg.risk.kill_switch_armed,
        status_line: "Connecting to keyless feeds...".to_string(),
        last_updated: None,
        bars: Vec::new(),
        book: None,
        paper_cash: Vec::new(),
        paper_positions: Vec::new(),
        recent_fills: Vec::new(),
        order_ticket: None,
        should_quit: false,
    };
    let router = KeylessRouter::new().context("failed to initialize keyless feed router")?;
    let paper_path = paper::db_path();
    // Ensure default paper cash is seeded before opening the desk.
    let _ = paper::open_account(cfg.currency)?;
    stockwise_tui::run_desk(state, router, cfg.risk, CostModel::us_zero(), paper_path).await
}

/// Launch the 15-tool `rmcp` MCP server (`stdio` or loopback-only streamable HTTP).
pub async fn run_mcp(cfg: &WorkspaceConfig, transport: &str, port: Option<u16>) -> Result<()> {
    let router = KeylessRouter::new().ok();
    let ctx = stockwise_mcp::McpContext {
        vault_dir: Vault::default_dir(),
        paper_db_path: paper::db_path(),
        default_currency: cfg.currency,
        risk_limits: cfg.risk,
        allow_short: false,
        router,
    };
    match transport {
        "stdio" => stockwise_mcp::serve_stdio(ctx).await,
        "http" => stockwise_mcp::serve_http(ctx, port.unwrap_or(8787)).await,
        other => bail_invalid!("unsupported MCP transport `{other}`: expected `stdio` or `http`"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backtest_does_not_name_a_fallback_currency() {
        let ids = |raw: &str| vec![raw.parse::<InstrumentId>().unwrap()];
        assert_eq!(currency_label(&ids("AAPL"), Currency::USD), "USD");
        assert_eq!(
            currency_label(&ids("VWRL.L"), Currency::USD),
            "(quote currency)"
        );
    }
}
