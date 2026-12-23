//! End-to-end runtime handlers wiring `stockwise-vault`, `stockwise-venues`, and
//! `stockwise-engine` into the 9-command StockWise CLI.

use crate::cli::config::WorkspaceConfig;
use crate::cli::error::{bail_invalid, bail_rejected};
use crate::cli::history;
use crate::cli::orders::{When, short_note};
use crate::cli::quotes::{self, emit_quotes};
use crate::cli::record;
use crate::cli::report::{self, BacktestOutput};
use crate::cli::symbols;
use crate::cli::{OutputFormat, VaultCommand, csv_escape, output};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{IsTerminal, Read};
use std::path::PathBuf;
use std::str::FromStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use stockwise_bus::{Clock, EventEnvelope, EventPriority, MonotonicSeq, WallClock};
use stockwise_engine::{
    CostModel, DEFAULT_ORDER_QTY, EngineError, LiveBackplane, LiveConfirmation, LiveOrderRouter,
    PaperBackplane, QuoteDate, ReplayConfig, StrategyContext, StrategyKind, benchmark::assess,
    check_order_pricing, monte_carlo_bootstrap, resolve_strategy, resolve_strategy_spec, run_cpcv,
    run_replay, run_walk_forward,
};
use stockwise_types::{
    Currency, ExecutionEvent, InstrumentId, MarketEvent, Money, OrderIntent, OrderType, Position,
    Price, Qty, Side, Tick, TimeInForce,
};
use stockwise_vault::{SegmentKind, SegmentMeta, Vault, VerifyResult};
use stockwise_venues::{
    ExecutionVenue, KeylessRouter, MarketFeed, OsKeyring, SecretBackend, VenueError,
    build_venue_catalog, ensure_bookable, ensure_supported, open_execution_venue,
    quote_currency_known, venue_account_key,
};

const DEFAULT_PAPER_CASH: Decimal = dec!(100_000);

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
        [
            "AAPL",
            "NVDA",
            "MSFT",
            "RELIANCE.NS",
            "TCS.NS",
            "^GSPC",
            "^NSEI",
            "BTC-USD",
        ]
        .map(String::from)
        .to_vec()
    } else {
        symbols.to_vec()
    }
}

fn default_backtest_symbols_or_fallback(symbols: &[String]) -> Vec<String> {
    if symbols.is_empty() {
        // Homogeneous default basket so single-cost-model replay works out of the box.
        vec!["AAPL".into(), "NVDA".into()]
    } else {
        symbols.to_vec()
    }
}

const CLOCK_WENT_BACK: &str = "this computer's clock showed a later day before, so the daily loss \
     limit counts from what your holdings cost until it gets there again";

/// A quote with its date and what its day began at. Costs no more than [`MarketFeed::fetch_quote`].
async fn fetch_dated_quote(
    router: &KeylessRouter,
    id: &InstrumentId,
) -> Result<(Tick, QuoteDate), VenueError> {
    let (tick, prev) = if id.is_crypto_pair() {
        (router.fetch_quote(id).await?, None)
    } else {
        router.fetch_quote_with_prev_close(id).await?
    };
    let date = QuoteDate::of(&tick, prev, WallClock::new().now_ns());
    Ok((tick, date))
}

/// Prices of the holdings in `currency` that `existing` lacks. Their dates are added to `dates`.
async fn fetch_open_position_marks(
    router: &KeylessRouter,
    paper: &PaperBackplane,
    currency: Currency,
    existing: &BTreeMap<InstrumentId, Price>,
    dates: &mut BTreeMap<InstrumentId, QuoteDate>,
) -> Result<BTreeMap<InstrumentId, Price>> {
    let mut marks = existing.clone();
    for pos in paper.positions()? {
        if pos.currency != currency
            || pos.net_qty().is_zero()
            || marks.contains_key(&pos.instrument)
        {
            continue;
        }
        // A holding the feeds cannot price is carried at cost so it does not block other orders.
        if ensure_supported(&pos.instrument).is_err()
            && let Some(cost) = pos.avg_unit_cost()
        {
            eprintln!(
                "warning: no quote for {}, valuing it at cost",
                pos.instrument
            );
            marks.insert(pos.instrument, Price::try_new(cost)?);
            continue;
        }
        let (tick, date) = fetch_dated_quote(router, &pos.instrument)
            .await
            .with_context(|| {
                format!(
                    "failed to fetch live mark price for open position {}",
                    pos.instrument
                )
            })?;
        dates.insert(pos.instrument.clone(), date);
        marks.insert(pos.instrument, tick.last);
    }
    Ok(marks)
}

/// Holdings no feed can price, which [`fetch_open_position_marks`] carries at cost.
fn carried_at_cost(marks: &BTreeMap<InstrumentId, Price>) -> BTreeSet<InstrumentId> {
    let ids = marks.keys().filter(|id| ensure_supported(id).is_err());
    ids.cloned().collect()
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

fn paper_db_path() -> PathBuf {
    dirs::data_local_dir()
        .map(|d| d.join("stockwise").join("paper.db"))
        .or_else(|| dirs::home_dir().map(|h| h.join(".stockwise").join("paper.db")))
        .unwrap_or_else(|| PathBuf::from(".stockwise").join("paper.db"))
}

pub(super) fn open_paper_backplane(default_currency: Currency) -> Result<PaperBackplane> {
    let path = paper_db_path();
    let mut paper = PaperBackplane::open(&path)
        .with_context(|| format!("failed to open paper ledger at {}", path.display()))?;
    if paper.cash_balances()?.is_empty() {
        paper.deposit(Money::new(DEFAULT_PAPER_CASH, default_currency))?;
    }
    Ok(paper)
}

fn make_client_order_id(prefix: &str) -> String {
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{prefix}-{ns}")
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
        let alerts = crate::cli::alerts::Alerts::new(&cfg.alerts, cfg.alert_webhook().as_deref())?;
        return record::watch_stream(router, &ids, interval, format, alerts).await;
    }

    let mut rows = Vec::with_capacity(ids.len());
    let mut errors = Vec::new();
    let mut first_error = None;
    for id in &ids {
        match router.fetch_quote_with_prev_close(id).await {
            Ok((tick, prev)) => rows.push(quotes::quote_row(id, &tick, prev)),
            Err(err) => {
                errors.push(symbols::plain_error(id, &err));
                rows.push(quotes::failed_row(id, &err));
                first_error.get_or_insert(err);
            }
        }
    }
    // When everything failed, the returned error carries the reasons.
    let all_failed = errors.len() == ids.len();
    if all_failed {
        rows.clear();
    }
    let warnings: &[String] = if all_failed { &[] } else { &errors };
    emit_quotes(format, &rows, warnings, true)?;
    match first_error {
        Some(err) if all_failed => {
            let reasons = errors.join("; ");
            if format == OutputFormat::Json {
                Err(err).with_context(|| reasons)
            } else {
                bail!("{reasons}")
            }
        }
        _ => Ok(()),
    }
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

/// Execute `stockwise backtest <STRATEGY> [--symbols ...] [--walkforward] [--cpcv] [--monte-carlo N]`.
pub async fn run_backtest(
    cfg: &WorkspaceConfig,
    args: &report::BacktestArgs,
    format: OutputFormat,
) -> Result<()> {
    let strategy_spec = args.strategy.as_str();
    let query = &args.query;
    if let Some(path) = &args.report {
        report::check_target(path, args.force)?;
    }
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
        initial_cash: Money::new(DEFAULT_PAPER_CASH, base_currency),
        cost_model: base_cost_model,
        risk_limits: cfg.risk,
        allow_short: false,
        fill_timing: args.fill_timing,
    };
    // Read a strategy file once, so every part of the report describes the same settings.
    let mut spec = resolve_strategy_spec(strategy_spec, Qty::new(DEFAULT_ORDER_QTY))
        .with_context(|| format!("failed to load strategy `{strategy_spec}`"))?;
    if let Some(size) = args.size.as_deref() {
        spec = spec
            .with_size(size)
            .with_context(|| format!("cannot use `--size {size}`"))?;
    }
    spec = spec.with_symbols(&ids);
    spec.check_limits(&cfg.risk)
        .with_context(|| format!("failed to load strategy `{strategy_spec}`"))?;
    let mut strat = spec
        .clone()
        .build()
        .with_context(|| format!("failed to load strategy `{strategy_spec}`"))?;
    let result = run_replay(strat.as_mut(), &events, &replay_cfg)
        .with_context(|| format!("backtest replay failed for `{strategy_spec}`"))?;
    for warning in strat.warnings() {
        eprintln!("warning: {warning}");
    }

    let wf = if args.walkforward {
        if events.len() < 40 {
            bail!(
                "`--walkforward` requires at least 40 bars across selected symbols; got {}",
                events.len()
            );
        }
        let train = (events.len() / 2).max(20);
        let test = (events.len() / 5).max(10);
        // Every fold starts without history, so a basket that is still warming up never trades.
        let warmup = spec.warmup_bars();
        if spec.kind == StrategyKind::Rebalance && warmup * ids.len() >= test {
            bail_invalid!(
                "`--walkforward` would test this basket on {} bars per symbol, but its indicators \
                 need {warmup} bars first; use more history or shorter windows",
                test / ids.len()
            );
        }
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

    let mc = args.monte_carlo.and_then(|iters| {
        let rets = result.period_returns();
        monte_carlo_bootstrap(rets.get(1..)?, iters as usize, 42)
    });

    let cv = if args.cpcv {
        Some(
            run_cpcv(&spec, &events, &replay_cfg)
                .with_context(|| format!("cross-validation failed for `{strategy_spec}`"))?,
        )
    } else {
        None
    };

    let index = report::index_bars(&router, &vault, &ids, kind, &events).await;
    let assessment = assess(
        &result,
        &events,
        &replay_cfg.cost_model,
        index,
        spec.warmup_bars(),
    )?;
    let symbols: Vec<String> = ids.iter().map(ToString::to_string).collect();
    let output = BacktestOutput {
        symbol: symbols.join(","),
        bars: total_bars,
        result,
        walk_forward: wf,
        monte_carlo: mc,
        cpcv: cv,
        assessment,
    };
    let run = report::Run::new(args, ids, spec, replay_cfg, kind, &events);
    report::emit(&output, &run, format)
}

/// Signed units of `id` in the paper ledger, without creating one.
fn held_qty(id: &InstrumentId) -> Result<Decimal> {
    let path = paper_db_path();
    if !path.exists() {
        return Ok(Decimal::ZERO);
    }
    let positions = PaperBackplane::open(&path)?.positions()?;
    Ok(positions
        .iter()
        .find(|p| p.instrument == *id)
        .map_or(Decimal::ZERO, Position::net_qty))
}

/// Execute `stockwise order buy|sell` against persistent SQLite `PaperBackplane`.
#[allow(clippy::too_many_arguments)]
pub async fn run_paper_order(
    cfg: &WorkspaceConfig,
    side: Side,
    symbol_raw: &str,
    qty_raw: &str,
    limit_raw: Option<&str>,
    dry_run: bool,
    intraday: bool,
    format: OutputFormat,
) -> Result<()> {
    symbols::refuse_for_order(symbol_raw)?;
    symbols::note_listed(symbol_raw);
    let id: InstrumentId = symbol_raw
        .parse()
        .with_context(|| format!("invalid symbol `{symbol_raw}`"))?;
    ensure_supported(&id)?;
    let Some(cost_model) = CostModel::for_order(&id, intraday) else {
        bail_invalid!("--intraday applies only to Indian (NSE/BSE) symbols, got {id}");
    };
    let qty_dec = Decimal::from_str(qty_raw.trim())
        .with_context(|| format!("invalid decimal quantity `{qty_raw}`"))?;
    if qty_dec <= Decimal::ZERO {
        bail_invalid!("order quantity must be strictly positive, got {qty_dec}");
    }
    if !quote_currency_known(&id) {
        // Read the ledger only if there is one: a dry run must not create it.
        let path = paper_db_path();
        let positions = if path.exists() {
            PaperBackplane::open(&path)?.positions()?
        } else {
            Vec::new()
        };
        ensure_bookable(&id, side, Qty::new(qty_dec), &positions)?;
    }
    let order_type = match limit_raw {
        Some(raw) => {
            let p = Decimal::from_str(raw.trim())
                .with_context(|| format!("invalid limit price `{raw}`"))?;
            OrderType::Limit {
                price: Price::try_new(p)?,
            }
        }
        None => OrderType::Market,
    };
    if dry_run {
        // Preview uses explicit limit price if provided, otherwise fetches live reference quote.
        let preview_price = match order_type {
            OrderType::Limit { price } => price,
            _ => {
                KeylessRouter::new()?
                    .fetch_quote(&id)
                    .await
                    .with_context(|| format!("failed to fetch live reference price for {id}"))?
                    .last
            }
        };
        let mut preview = crate::cli::validate_order_preview(
            cfg,
            if side == Side::Buy { "buy" } else { "sell" },
            symbol_raw,
            qty_raw,
            Some(&preview_price.to_string()),
        )?;
        if intraday && matches!(order_type, OrderType::Limit { .. }) {
            // Whether the limit fills at once depends on the market, as for the real order.
            let last = KeylessRouter::new()?
                .fetch_quote(&id)
                .await
                .with_context(|| format!("failed to fetch live reference price for {id}"))?
                .last;
            check_order_pricing(order_type, side, last, &cost_model)?;
        }
        let costs = cost_model.estimate_order(
            side,
            preview_price,
            Qty::new(qty_dec),
            id.infer_currency(cfg.currency),
            matches!(order_type, OrderType::Market),
        );
        if costs.is_none() {
            bail_invalid!("cannot estimate the cost of {qty_dec} {id}: quantity out of range");
        }
        preview.costs = costs;
        crate::cli::emit_order_preview(format, &preview)?;
        if let Some(note) = short_note(When::DryRun, side, qty_dec, held_qty(&id)?, &id) {
            eprintln!("{note}");
        }
        return Ok(());
    }

    // Always use a live market quote as reference_price for paper execution so an unmarketable
    // limit order cannot masquerade as market data and self-fill at its own limit price.
    let router = KeylessRouter::new()?;
    let (tick, date) = fetch_dated_quote(&router, &id)
        .await
        .with_context(|| format!("failed to fetch live reference price for {id}"))?;
    let ref_price = tick.last;
    let mut dates = BTreeMap::from([(id.clone(), date)]);

    let intent = OrderIntent::Submit {
        client_order_id: make_client_order_id("cli"),
        instrument: id.clone(),
        side,
        qty: Qty::new(qty_dec),
        order_type,
        tif: TimeInForce::Day,
    };

    let currency = id.infer_currency(cfg.currency);
    let mut paper = open_paper_backplane(cfg.currency)?;
    paper.ensure_currency_cash(Money::new(DEFAULT_PAPER_CASH, currency))?;
    let mut initial_marks = BTreeMap::new();
    initial_marks.insert(id.clone(), ref_price);
    let marks =
        fetch_open_position_marks(&router, &paper, currency, &initial_marks, &mut dates).await?;
    let held = held_qty(&id)?;
    paper.set_not_current(carried_at_cost(&marks));
    paper.set_quote_dates(&dates);
    let event = paper.execute_order_with_marks(
        &intent,
        ref_price,
        currency,
        &cost_model,
        &cfg.risk,
        &marks,
    )?;
    if paper.clock_went_back() {
        eprintln!("warning: {CLOCK_WENT_BACK}");
    }
    emit_execution_event(format, &event, true)?;
    let when = match event {
        ExecutionEvent::Filled(_) => Some(When::Filled),
        ExecutionEvent::Accepted { .. } => Some(When::Waiting),
        _ => None,
    };
    if let Some(note) = when.and_then(|w| short_note(w, side, qty_dec, held, &id)) {
        eprintln!("{note}");
    }
    if let ExecutionEvent::Rejected {
        client_order_id,
        reason,
    } = event
    {
        bail_rejected!("order {client_order_id} rejected: {reason}");
    }
    Ok(())
}

pub fn run_paper_cancel(cfg: &WorkspaceConfig, order_id: &str, format: OutputFormat) -> Result<()> {
    let mut paper = open_paper_backplane(cfg.currency)?;
    let event = paper.cancel_order(order_id)?;
    emit_execution_event(format, &event, true)?;
    if let ExecutionEvent::Rejected {
        client_order_id,
        reason,
    } = event
    {
        bail_rejected!("cancel {client_order_id} rejected: {reason}");
    }
    Ok(())
}

pub fn run_paper_status(
    cfg: &WorkspaceConfig,
    order_id: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    let paper = open_paper_backplane(cfg.currency)?;
    let fills = paper.recent_fills_filtered(order_id, 25)?;
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&fills)?),
        OutputFormat::Csv => {
            println!(
                "client_order_id,venue_order_id,instrument,side,fill_price,fill_qty,fee,ts_ns"
            );
            for f in &fills {
                println!(
                    "{},{},{},{:?},{},{},{},{}",
                    csv_escape(&f.client_order_id),
                    csv_escape(&f.venue_order_id),
                    csv_escape(&f.instrument.to_string()),
                    f.side,
                    f.fill_price,
                    f.fill_qty.as_decimal(),
                    f.fee.amount,
                    f.ts_ns
                );
            }
        }
        OutputFormat::Human => {
            if fills.is_empty() {
                println!("no paper fills yet ({})", paper_db_path().display());
                return Ok(());
            }
            for f in &fills {
                println!(
                    "{} {:?} {} {} @ {} (fee {} {})",
                    f.client_order_id,
                    f.side,
                    f.fill_qty.as_decimal(),
                    f.instrument,
                    f.fill_price,
                    f.fee.amount,
                    f.fee.currency.code()
                );
            }
        }
    }
    Ok(())
}

pub fn run_paper_positions(cfg: &WorkspaceConfig, format: OutputFormat) -> Result<()> {
    let paper = open_paper_backplane(cfg.currency)?;
    let positions = paper.positions()?;
    let cash = paper.cash_balances()?;
    match format {
        OutputFormat::Json => {
            let val = output::positions_json(&cash, &positions, cfg.lots.len());
            println!("{}", serde_json::to_string_pretty(&val)?);
        }
        OutputFormat::Csv => print!("{}", output::positions_csv(&positions, &cash)),
        OutputFormat::Human => {
            println!("Paper Cash:");
            for c in &cash {
                println!("  {} {}", c.amount, c.currency.code());
            }
            println!("Paper Positions ({}):", positions.len());
            for p in &positions {
                println!(
                    "  {:<20} qty={} avg={} realized={}",
                    p.instrument,
                    p.net_qty(),
                    p.avg_unit_cost()
                        .map(|d| d.to_string())
                        .unwrap_or_else(|| "-".into()),
                    p.realized_pnl
                );
            }
            if !cfg.lots.is_empty() {
                println!("Declarative Watch Lots (config): {}", cfg.lots.len());
            }
        }
    }
    Ok(())
}

fn emit_execution_event(
    format: OutputFormat,
    event: &ExecutionEvent,
    include_csv_header: bool,
) -> Result<()> {
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(event)?),
        OutputFormat::Csv => {
            if include_csv_header {
                println!("{}", output::EVENT_CSV_HEADER);
            }
            println!("{}", output::execution_event_csv_row(event));
        }
        OutputFormat::Human => match event {
            ExecutionEvent::Filled(f) => println!(
                "[FILLED] {} {:?} {} {} @ {} (fee {} {})",
                f.client_order_id,
                f.side,
                f.fill_qty.as_decimal(),
                f.instrument,
                f.fill_price,
                f.fee.amount,
                f.fee.currency.code()
            ),
            ExecutionEvent::Accepted {
                client_order_id,
                venue_order_id,
            } => println!("[ACCEPTED] {client_order_id} -> {venue_order_id}"),
            ExecutionEvent::Cancelled { client_order_id } => {
                println!("[CANCELLED] {client_order_id}")
            }
            ExecutionEvent::Rejected {
                client_order_id,
                reason,
            } => println!("[REJECTED] {client_order_id}: {reason}"),
        },
    }
    Ok(())
}

/// Execute `stockwise run <STRATEGY> [--paper | --live --yes-live] [--headless]`.
pub async fn run_live_or_paper(
    cfg: &WorkspaceConfig,
    strategy_spec: &str,
    symbols: &[String],
    live: bool,
    yes_live: bool,
    format: OutputFormat,
) -> Result<()> {
    let list = default_symbols_or_fallback(symbols);
    let ids = parse_ids(&list)?;
    let mut strat = resolve_strategy(strategy_spec, Qty::new(DEFAULT_ORDER_QTY))
        .with_context(|| format!("failed to load strategy `{strategy_spec}`"))?;
    for id in &ids {
        ensure_bookable(id, Side::Buy, Qty::new(dec!(1)), &[])?;
    }
    let router = KeylessRouter::new()?;
    let clock = WallClock::new();
    let interval = Duration::from_millis(cfg.refresh_ms.max(500));

    if live {
        if !yes_live {
            bail_rejected!("live run blocked: pass `--yes-live` to confirm live execution intent");
        }
        let kr = OsKeyring;
        let venue = open_execution_venue("alpaca", &kr, false)
            .context("live execution requires configured venue credentials in OS keyring")?;
        let _backplane = LiveBackplane::new(
            VenueRouterAdapter::new(venue),
            LiveConfirmation { live, yes_live },
            cfg.risk,
        )?;
        bail!(
            "live execution adapter validated for {} (confirmation + RiskGate armed); streaming order loop activates once broker session health check passes",
            strategy_spec
        );
    }

    let mut paper = open_paper_backplane(cfg.currency)?;
    let run_prefix = make_client_order_id("run");
    let mut seq = 0u64;
    let mut first_csv_exec = true;
    let mut last_prices = BTreeMap::new();
    let mut dates = BTreeMap::new();
    let mut failed = BTreeSet::new();
    eprintln!(
        "running strategy `{}` in PAPER mode on {} (Ctrl+C to stop)...",
        strat.name(),
        list.join(", ")
    );
    loop {
        for id in &ids {
            if let Ok((tick, date)) = fetch_dated_quote(&router, id).await {
                last_prices.insert(id.clone(), tick.last);
                dates.insert(id.clone(), date);
                failed.remove(id);
                let ts_ns = tick.ts_ns;
                let evt = MarketEvent::Tick(tick);
                let env = EventEnvelope::new(MonotonicSeq(seq), ts_ns, EventPriority::Market, evt);
                seq = seq.wrapping_add(1);
                let intents = {
                    let ctx = StrategyContext::new(&clock, paper.ledger(), &last_prices);
                    strat.on_event(&env, &ctx)
                };
                for intent in intents {
                    let namespaced = match intent {
                        OrderIntent::Submit {
                            client_order_id,
                            instrument,
                            side,
                            qty,
                            order_type,
                            tif,
                        } => OrderIntent::Submit {
                            client_order_id: format!("{run_prefix}-{client_order_id}"),
                            instrument,
                            side,
                            qty,
                            order_type,
                            tif,
                        },
                        other => other,
                    };
                    let ref_px = last_prices[id];
                    let order_ccy = id.infer_currency(cfg.currency);
                    if let Err(e) =
                        paper.ensure_currency_cash(Money::new(DEFAULT_PAPER_CASH, order_ccy))
                    {
                        eprintln!("paper cash init error: {e}");
                        continue;
                    }
                    let marks = match fetch_open_position_marks(
                        &router,
                        &paper,
                        order_ccy,
                        &last_prices,
                        &mut dates,
                    )
                    .await
                    {
                        Ok(m) => m,
                        Err(e) => {
                            eprintln!("paper mark fetch error: {e}");
                            continue;
                        }
                    };
                    paper.set_not_current(&carried_at_cost(&marks) | &failed);
                    paper.set_quote_dates(&dates);
                    match paper.execute_order_with_marks(
                        &namespaced,
                        ref_px,
                        order_ccy,
                        &cost_model_for(id),
                        &cfg.risk,
                        &marks,
                    ) {
                        Ok(exec) => {
                            emit_execution_event(format, &exec, first_csv_exec)?;
                            first_csv_exec = false;
                            let exec_env = EventEnvelope::new(
                                MonotonicSeq(seq),
                                clock.now_ns(),
                                EventPriority::Execution,
                                exec,
                            );
                            seq = seq.wrapping_add(1);
                            let ctx = StrategyContext::new(&clock, paper.ledger(), &last_prices);
                            strat.on_execution(&exec_env, &ctx);
                        }
                        Err(e) => eprintln!("paper order error: {e}"),
                    }
                }
            } else {
                failed.insert(id.clone());
            }
        }
        tokio::select! {
            _ = tokio::signal::ctrl_c() => return Ok(()),
            _ = tokio::time::sleep(interval) => {}
        }
    }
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

/// Launch the live terminal desk.
pub async fn run_tui(cfg: &WorkspaceConfig, symbols: &[String]) -> Result<()> {
    if !std::io::stdout().is_terminal() {
        bail_invalid!(
            "the desk needs an interactive terminal; use `stockwise watch` to print quotes"
        );
    }
    let state = desk_state(cfg, symbols)?;
    let router = KeylessRouter::new().context("failed to initialize keyless feed router")?;
    let paper_path = paper_db_path();
    // Ensure default paper cash is seeded before opening the desk.
    let _ = open_paper_backplane(cfg.currency)?;
    stockwise_tui::run_desk(state, router, cfg.risk, paper_path).await
}

/// The desk as it opens, before any quote. `symbols` holds the configured symbols unless
/// others were asked for on the command line.
fn desk_state(cfg: &WorkspaceConfig, symbols: &[String]) -> Result<stockwise_tui::DeskState> {
    let group = |name: &str, ids| stockwise_tui::WatchGroupState::new(name, ids);
    let ids = parse_ids(&default_symbols_or_fallback(symbols))?;
    let configured = cfg.all_watch_symbols();
    let mut groups = if configured.is_empty() || ids != configured {
        vec![group("watch", ids)]
    } else {
        cfg.groups
            .iter()
            .map(|g| group(&g.name, g.watch.clone()))
            .collect()
    };

    let declared = super::portfolio::declared_positions(cfg);
    let unlisted: Vec<InstrumentId> = declared
        .iter()
        .map(|p| p.instrument.clone())
        .filter(|id| groups.iter().all(|g| !g.symbols.contains(id)))
        .collect();
    if !unlisted.is_empty() {
        groups.push(group("holdings", unlisted));
    }

    let mut state = stockwise_tui::DeskState::new(groups, cfg.currency, cfg.refresh_ms);
    state.kill_switch_armed = cfg.risk.kill_switch_armed;
    state.declared_positions = declared;
    Ok(state)
}

/// Launch the 15-tool `rmcp` MCP server (`stdio` or loopback-only streamable HTTP).
pub async fn run_mcp(cfg: &WorkspaceConfig, transport: &str, port: Option<u16>) -> Result<()> {
    let router = KeylessRouter::new().ok();
    let ctx = stockwise_mcp::McpContext {
        vault_dir: Vault::default_dir(),
        paper_db_path: paper_db_path(),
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

    #[tokio::test]
    async fn a_holding_the_feeds_cannot_price_is_marked_at_cost() {
        let mut paper = PaperBackplane::open_in_memory().unwrap();
        paper
            .deposit(Money::new(DEFAULT_PAPER_CASH, Currency::USD))
            .unwrap();
        let id: InstrumentId = "KRAKEN:BTC-USD".parse().unwrap();
        let price = Price::try_new(dec!(100)).unwrap();
        let intent = OrderIntent::Submit {
            client_order_id: "old-holding".into(),
            instrument: id.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(1)),
            order_type: OrderType::Market,
            tif: TimeInForce::Day,
        };
        paper
            .execute_order(
                &intent,
                price,
                Currency::USD,
                &CostModel::none(),
                &WorkspaceConfig::default().risk,
            )
            .unwrap();
        let cost = paper.positions().unwrap()[0].lots[0].unit_cost;

        let router = KeylessRouter::new().unwrap();
        let marks = fetch_open_position_marks(
            &router,
            &paper,
            Currency::USD,
            &BTreeMap::new(),
            &mut BTreeMap::new(),
        )
        .await
        .unwrap();
        assert_eq!(marks[&id], cost);
    }

    #[test]
    fn the_desk_shows_every_symbol_before_and_after_its_first_quote() {
        let cfg = WorkspaceConfig::load_from_str(
            r#"
            [[groups]]
            name = "india"
            watch = ["RELIANCE.NS"]
            [[groups]]
            name = "us"
            watch = ["AAPL", "NVDA"]
            [[lots]]
            symbol = "RELIANCE.NS"
            qty = "10"
            unit_cost = "1200"
            fee = "5"
            [[lots]]
            symbol = "MSFT"
            qty = "1"
            unit_cost = "400"
            "#,
        )
        .unwrap();
        let symbols: Vec<String> = cfg
            .all_watch_symbols()
            .iter()
            .map(|i| i.to_string())
            .collect();
        let mut state = desk_state(&cfg, &symbols).unwrap();
        let names: Vec<_> = state.groups.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, ["india", "us", "holdings"]);
        let line = |state: &_| {
            let screen = stockwise_tui::render_text(state, 80, 24);
            let line = screen.lines().find(|l| l.contains("RELIANCE.NS"));
            line.unwrap_or_else(|| panic!("no row in\n{screen}"))
                .to_string()
        };
        assert!(line(&state).contains("loading"));

        state.apply_quote(&stockwise_types::Tick {
            instrument: "RELIANCE.NS".parse().unwrap(),
            ts_ns: 1,
            last: Price::try_new(dec!(1235)).unwrap(),
            size: Qty::ZERO,
            bid: None,
            ask: None,
            session: stockwise_types::SessionState::Regular,
        });
        // 10 shares bought at 1200 with a fee of 5: 10 * 35 - 5.
        let row = line(&state);
        assert!(row.contains("1235.00") && row.contains("+345"), "{row}");

        let typed = desk_state(&cfg, &["TCS.NS".to_string()]).unwrap();
        assert_eq!(typed.groups[0].symbols[0].symbol(), "TCS.NS");
    }
}
