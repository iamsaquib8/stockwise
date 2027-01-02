//! End-to-end runtime handlers wiring `stockwise-vault`, `stockwise-venues`, and
//! `stockwise-engine` into the StockWise CLI.

use crate::cli::account;
use crate::cli::compare::{self, Comparison};
use crate::cli::config::WorkspaceConfig;
use crate::cli::error::{bail_invalid, bail_rejected};
use crate::cli::exchange_time::local_date;
use crate::cli::figures;
use crate::cli::history;
use crate::cli::last_test;
use crate::cli::quotes::{self, QuoteRow, emit_quotes};
use crate::cli::record;
use crate::cli::references;
use crate::cli::report::{self, BacktestOutput};
use crate::cli::symbol_file::SymbolFile;
use crate::cli::symbols;
use crate::cli::tested;
use crate::cli::{
    OutputFormat, VaultCommand, broker, csv_escape, output, own, paper, statusbar, vault_check,
};
use anyhow::{Context, Result, bail};
use std::io::{IsTerminal, Read};
use std::time::Duration;
use stockwise_engine::{
    CostModel, DEFAULT_ORDER_QTY, DividendSet, FillTiming, ReplayConfig, TomlStrategySpec,
    benchmark::assess, benchmark::is_crypto, breakdown, calendar::bars_per_year, cold_symbols,
    lead_bars, loss_limit_effect, monte_carlo_bootstrap, period_count, resolve_strategy_spec,
    run_cpcv, run_cpcv_all, run_replay_after, run_walk_forward, split_warmup,
};
use stockwise_types::{Bar, Currency, InstrumentId, MarketEvent, Money, Qty};
use stockwise_vault::{OwnPrices, SegmentKind, SegmentMeta, Vault, VerifyResult};
use stockwise_venues::feeds::massive;
use stockwise_venues::frames::Known;
use stockwise_venues::history::{saved_dividends, unofficial_text};
use stockwise_venues::{
    Backup, BrokerQuotes, Instead, KeylessRouter, MarketFeed, OsKeyring, SecretBackend, TimeFrame,
    VenueError, build_venue_catalog, ensure_supported, open_execution_venue, session,
    venue_account_key,
};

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

/// Result of fetching watch quotes for a batch of instruments.
#[derive(Debug)]
pub(super) struct WatchFetch {
    pub(super) rows: Vec<QuoteRow>,
    /// One error message per symbol whose fetch failed.
    pub(super) errors: Vec<String>,
    /// Non-fatal listing warnings for symbols whose quote succeeded (e.g. BSE notices).
    pub(super) warnings: Vec<String>,
    pub(super) first_error: Option<VenueError>,
}

/// Combine rows, fetch errors, listing warnings, and source notes for `run_watch`.
///
/// Returns `(all_failed, warnings)`.
pub(super) fn finalize_watch(
    id_count: usize,
    rows: &mut Vec<QuoteRow>,
    errors: &mut Vec<String>,
    listing_warnings: Vec<String>,
    broker_problem: Option<String>,
) -> (bool, Vec<String>) {
    let mut notes: Vec<String> = rows.iter().filter_map(|r| r.source_note.clone()).collect();
    notes.dedup();
    let shown_at = chrono::Utc::now().timestamp();
    for last in rows.iter_mut().filter_map(|row| row.last_good.as_mut()) {
        last.age_until(shown_at);
    }
    // When everything failed, the returned error carries the reasons.
    let all_failed = errors.len() == id_count;
    if all_failed {
        rows.retain(|row| row.last_good.is_some());
        errors.extend(broker_problem);
        (true, Vec::new())
    } else {
        let mut warnings = std::mem::take(errors);
        warnings.extend(listing_warnings);
        warnings.extend(notes);
        (false, warnings)
    }
}

/// A row for each of `ids`, why some failed, non-fatal listing warnings, and the first fetch error.
pub(super) async fn watch_rows(
    router: &KeylessRouter,
    ids: &[InstrumentId],
    choose: symbols::Choose<'_>,
) -> Result<WatchFetch> {
    let mut rows = Vec::with_capacity(ids.len());
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let mut first_error = None;
    let mut searches = 3;
    let now = chrono::Utc::now().timestamp();
    for id in ids {
        let mut id = id.clone();
        loop {
            let err = match router.fetch_quote_and_source(&id).await {
                Ok(quoted) => {
                    statusbar::keep_row(&id, &statusbar::Row::shown(&id, &quoted, now));
                    rows.push(QuoteRow::shown(&id, &quoted));
                    if let Some(note) =
                        stockwise_venues::symbols::bse_listing_warning(&id, None, false)
                    {
                        warnings.push(note);
                    }
                    break;
                }
                Err(err) => err,
            };
            let failed_at = chrono::Utc::now().timestamp();
            let (mut row, mut warning) = quotes::failed_with_last(&id, &err, None, failed_at);
            let unknown = symbols::is_unknown(&id, &err);
            let mut err = anyhow::Error::new(err);
            if unknown && searches > 0 {
                searches -= 1;
                err = symbols::explained(&id, err).await;
                if let Some(picked) = symbols::choose_instead(&err, choose) {
                    id = picked;
                    continue;
                }
                warning = err.to_string();
                row.error = Some(warning.clone());
            }
            errors.push(warning);
            rows.push(row);
            // Its own sentence is among the reasons already.
            first_error.get_or_insert(err.downcast::<VenueError>()?);
            break;
        }
    }
    Ok(WatchFetch {
        rows,
        errors,
        warnings,
        first_error,
    })
}

/// Execute `stockwise watch [SYMBOLS...] [--stream]`.
pub async fn run_watch(
    cfg: &WorkspaceConfig,
    symbols: &[String],
    stream: bool,
    format: OutputFormat,
    choose: symbols::Choose<'_>,
) -> Result<()> {
    let list = default_symbols_or_fallback(symbols);
    let mut ids = parse_ids(&list)?;
    let router = KeylessRouter::new().context("failed to initialize keyless feed router")?;
    if stream {
        if choose.is_some() {
            for id in &mut ids {
                *id = symbols::ask_if_unknown(&router, id, choose).await;
            }
        }
        let interval = Duration::from_millis(cfg.refresh_ms.max(250));
        let alerts = crate::cli::alerts::Alerts::new(&cfg.alerts, cfg.alert_webhook().as_deref())?;
        return record::watch_stream(router, &ids, interval, format, alerts).await;
    }

    let router = broker::router(cfg)?;
    let mut fetched = watch_rows(&router, &ids, choose).await?;
    let broker_problem = router.broker().and_then(BrokerQuotes::problem);
    let (all_failed, warnings) = finalize_watch(
        ids.len(),
        &mut fetched.rows,
        &mut fetched.errors,
        fetched.warnings,
        broker_problem,
    );
    emit_quotes(format, &fetched.rows, &warnings, true)?;
    match fetched.first_error {
        Some(err) if all_failed => {
            let reasons = fetched.errors.join("; ");
            if format == OutputFormat::Json {
                Err(err).with_context(|| reasons)
            } else {
                bail!("{reasons}")
            }
        }
        _ => Ok(()),
    }
}

/// The saved daily bars of `id` as `json` or CSV. Refused for a share that was `picked` from a list and
/// has none: the list does not say what is saved, and an empty export would replace an older file.
fn export_text(vault: &Vault, id: &InstrumentId, picked: bool, format: &str) -> Result<String> {
    let (kind, from, to) = (SegmentKind::Bars1d, i64::MIN, i64::MAX);
    if picked && vault.read_bars(id, kind, from, to)?.is_empty() {
        let symbol = id.symbol();
        bail_invalid!(
            "no daily prices are saved for {symbol}; run `stockwise vault pull {symbol}` first"
        );
    }
    Ok(if format == "json" {
        vault.export_bars_json(id, kind, from, to)?
    } else {
        vault.export_bars_csv(id, kind, from, to)?
    })
}

/// Execute `stockwise vault <pull|record|ls|verify|check|export>`.
pub async fn run_vault(action: &VaultCommand, format: OutputFormat) -> Result<()> {
    // Before the vault is opened, which can change it.
    if let VaultCommand::Check(args) = action {
        return vault_check::run(args, format);
    }
    let vault_dir = paper::vault_dir();
    let vault = Vault::open(&vault_dir)
        .with_context(|| format!("failed to open vault at {}", vault_dir.display()))?;
    let choose = symbols::chooser(format);

    match action {
        VaultCommand::Pull {
            file: Some(path),
            resolution,
            from,
            to,
            ..
        } => {
            let file = SymbolFile::read(path)?;
            let feed = KeylessRouter::new()?;
            let (from, to) = (from.as_deref(), to.as_deref());
            history::pull_file(&feed, &vault, &file, resolution, from, to, format).await
        }
        VaultCommand::Pull {
            symbol,
            file: None,
            source,
            market,
            resolution,
            from,
            to,
        } => {
            let mut symbol = match symbol {
                Some(typed) => symbols::settle(std::slice::from_ref(typed), choose)
                    .await?
                    .pop(),
                None => None,
            };
            loop {
                let pulled = history::pull(
                    &vault,
                    symbol.as_deref(),
                    source.or(*market),
                    resolution,
                    from.as_deref(),
                    to.as_deref(),
                    format,
                )
                .await;
                let picked = pulled
                    .as_ref()
                    .err()
                    .and_then(|err| symbols::choose_instead(err, choose));
                match picked {
                    Some(id) => symbol = Some(id.to_string()),
                    None => return pulled,
                }
            }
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
        VaultCommand::Import {
            symbol,
            file,
            split_adjusted,
            currency,
            resolution,
            replace,
        } => {
            let asked = own::Import {
                symbol,
                file,
                split_adjusted: *split_adjusted,
                currency: currency.as_deref(),
                resolution,
                replace: *replace,
            };
            own::import(&vault_dir, asked, format)
        }
        VaultCommand::Ls { own } => {
            let opened = own.then(|| OwnPrices::open(&vault_dir)).transpose()?;
            let vault = opened.as_ref().map_or(&vault, OwnPrices::vault);
            let segments = vault.list_segments(None)?;
            emit_segments(
                format,
                &segments,
                &format!("{} segments in {}", segments.len(), vault.root().display()),
            )
        }
        VaultCommand::Verify { symbol, own } => {
            let opened = own.then(|| OwnPrices::open(&vault_dir)).transpose()?;
            let vault = opened.as_ref().map_or(&vault, OwnPrices::vault);
            let filter = symbol
                .as_deref()
                .map(|typed| symbols::settle_offline(typed, choose))
                .transpose()
                .context("invalid symbol filter")?
                .map(|(id, _)| id);
            let results = vault.verify_all(filter.as_ref())?;
            emit_verify(format, &results)?;
            let series = |r: &VerifyResult| (r.segment.instrument.clone(), r.segment.kind);
            let kept: Vec<_> = results.iter().filter(|r| r.newer).map(series).collect();
            let newer = kept.len();
            let damaged = results.iter().filter(|r| !r.ok && !r.newer);
            // Loading or downloading a series again would replace its newer files too.
            let (later, now): (Vec<_>, Vec<_>) = damaged.partition(|r| kept.contains(&series(r)));
            let failed = now.len();
            if newer > 0 {
                let mut keep = format!(
                    "{newer} price file(s) are from a newer StockWise; keep them, and update stockwise to read them"
                );
                if !later.is_empty() {
                    keep.push_str(&format!(
                        ". After that you can repair {} damaged file(s) of the same prices",
                        later.len()
                    ));
                }
                if failed == 0 {
                    bail_invalid!("{keep}");
                }
                eprintln!("note: {keep}");
            }
            if *own && failed > 0 {
                bail!(
                    "{failed} file(s) with your own prices are damaged; load them again with `stockwise vault import` and `--replace`"
                );
            }
            if failed > 0 {
                bail!(
                    "{failed} vault segment(s) failed integrity verification; `stockwise vault pull` \
                     with the symbol downloads damaged bars again"
                );
            }
            Ok(())
        }
        VaultCommand::Check(_) => unreachable!("answered above"),
        VaultCommand::Export {
            symbol,
            format: export_fmt,
            out,
        } => {
            let fmt_norm = output::export_format(format, export_fmt.as_deref())?;
            let (id, picked) = symbols::settle_offline(symbol, choose)?;
            let content = export_text(&vault, &id, picked, fmt_norm)?;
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

/// [`PriceList::for_all`], which refuses symbols that cannot be in one backtest.
///
/// [`PriceList::for_all`]: stockwise_engine::PriceList::for_all
pub(super) fn one_market(
    ids: &[InstrumentId],
    cfg: &WorkspaceConfig,
) -> Result<Option<(CostModel, Currency)>> {
    match cfg.charges.for_all(ids, cfg.currency) {
        Ok(market) => Ok(market),
        Err(why) => bail_invalid!("{why}"),
    }
}

/// The bars of `id` in `events`.
fn bars_of(id: &InstrumentId, events: &[MarketEvent]) -> Vec<Bar> {
    let bar = |event: &MarketEvent| match event {
        MarketEvent::Bar(bar) if bar.instrument == *id => Some(bar.clone()),
        _ => None,
    };
    events.iter().filter_map(bar).collect()
}

/// The day on which the first bar of `events` begins. A weekly one ends days later.
fn first_day(events: &[MarketEvent]) -> Option<chrono::NaiveDate> {
    let begins = |event: &MarketEvent| match event {
        MarketEvent::Bar(bar) => bar.open_ts_ns,
        other => other.ts_ns(),
    };
    let first = events.iter().min_by_key(|event| begins(event))?;
    Some(local_date(first.instrument(), begins(first)))
}

/// The strategies of `args`, ready for a test on `ids`. All are checked before anything is downloaded.
fn load_strategies(
    args: &report::BacktestArgs,
    ids: &[InstrumentId],
    cfg: &WorkspaceConfig,
    frame: TimeFrame,
) -> Result<Vec<TomlStrategySpec>> {
    let mut specs: Vec<TomlStrategySpec> = Vec::new();
    // Read a strategy file once, so every part of the report describes the same settings.
    for name in args.strategies() {
        let mut spec = resolve_strategy_spec(name, Qty::new(DEFAULT_ORDER_QTY))
            .with_context(|| format!("failed to load strategy `{name}`"))?;
        if let Some(size) = args.size.as_deref() {
            spec = spec
                .with_size(size)
                .with_context(|| format!("cannot use `--size {size}`"))?;
        }
        spec = spec
            .with_max_drawdown(cfg.max_drawdown_pct)
            .with_context(|| format!("failed to load strategy `{name}`"))?
            .with_symbols(ids)
            .on_bars(frame.bar_size())
            .for_backtest();
        spec.check_symbols()
            .and_then(|()| spec.check_limits(&cfg.risk))
            .and_then(|()| spec.reference_symbols())
            .with_context(|| format!("failed to load strategy `{name}`"))?;
        let own = figures::Own::needed_by([&spec])?;
        figures::check(&spec, ids, cfg.sec_contact.as_deref(), &own)?;
        if specs.iter().any(|s| s.name.trim() == spec.name.trim()) {
            bail_invalid!(
                "two of the strategies are called `{}`; give each file its own `name`",
                spec.name.trim()
            );
        }
        specs.push(spec);
    }
    Ok(specs)
}

/// Execute `stockwise backtest <STRATEGY> [--symbols ...] [--walkforward] [--cpcv] [--monte-carlo N]`.
pub async fn run_backtest(
    cfg: &WorkspaceConfig,
    args: &report::BacktestArgs,
    format: OutputFormat,
) -> Result<()> {
    let tested = backtest(cfg, args, format).await;
    tested.map_err(|e| SymbolFile::locate_in(args.query.file.as_ref(), e))
}

async fn backtest(
    cfg: &WorkspaceConfig,
    args: &report::BacktestArgs,
    format: OutputFormat,
) -> Result<()> {
    let query = &args.query;
    if let Some(path) = &args.report {
        if !args.others.is_empty() {
            bail_invalid!(
                "`--report` saves the page of one strategy; leave it out to compare several"
            );
        }
        report::check_target(path, args.force)?;
    }
    let list = default_backtest_symbols_or_fallback(&query.chosen());
    let raw_ids = parse_ids(&list)?;
    // Deduplicate instruments while preserving first-seen order.
    let mut seen = std::collections::BTreeSet::new();
    let mut ids: Vec<InstrumentId> = raw_ids
        .into_iter()
        .filter(|id| seen.insert(id.clone()))
        .collect();
    // What the symbols alone settle is refused before anything is downloaded.
    let vault = Vault::open(&paper::vault_dir())?;
    let frame = history::time_frame(&query.resolution)?;
    let kind = frame.base();
    for id in &ids {
        history::ensure_frame(frame, id)?;
    }
    let market = one_market(&ids, cfg);
    // A name that is no symbol looks like a share in another currency.
    match ids.iter().find(|id| symbols::names_no_market(id)) {
        Some(id) if query.own => {
            own::load_bars(vault.root(), id, kind, None, None, 0)?;
            market?
        }
        Some(id) => symbols::suggest(id, market).await?,
        None => market?,
    };

    let asked = history::date_range(query.from.as_deref(), query.to.as_deref())?;
    // Coins are asked for from another moment of the day than shares.
    let starts = ids.iter().map(|id| history::range_of(id, asked).0);
    let first_ns = starts.min().flatten();
    if frame == TimeFrame::M1 {
        eprintln!("warning: annualised ratios (Sharpe, Sortino) assume daily bars, not 1m");
    }
    let mut specs = load_strategies(args, &ids, cfg, frame)?;
    // Earlier bars get the indicators ready, so that the first day asked for can already trade. Several
    // strategies start on the day that suits the slowest of them.
    let warmups = specs.iter().map(TomlStrategySpec::warmup_bars);
    let warmup = warmups.max().unwrap_or(0);
    let lead_ns = frame.lead_ns(lead_bars(warmup));
    let router = KeylessRouter::new()?.with_backup(Backup::new(vault.root()));
    let mut events = Vec::new();
    let mut instead: Vec<Instead> = Vec::new();
    let mut missing_days = Vec::new();
    let mut unofficial_closes = Vec::new();
    let mut not_adjusted = Vec::new();
    let mut loading = history::Loading::new("prices", ids.len());
    for id in &mut ids {
        let (from_ns, to_ns) = history::range_of(id, asked);
        let (bars, unofficial) = if query.own {
            let (bars, adjusted) = own::load_bars(vault.root(), id, kind, from_ns, to_ns, lead_ns)?;
            let known = Known::of(frame, None, to_ns).at_the_end_of(&bars);
            let bars = history::build(frame, bars, known)?;
            not_adjusted.extend((!adjusted).then(|| own::not_adjusted_text(id)));
            (bars, None)
        } else {
            let loaded = history::load_frame(
                loading.next(id),
                query.source,
                &router,
                &vault,
                id,
                frame,
                from_ns,
                to_ns,
                lead_ns,
            )
            .await;
            let loaded = symbols::suggest(id, loaded).await?;
            instead.extend(loaded.instead);
            (loaded.bars, loaded.unofficial)
        };
        unofficial_closes.extend(unofficial);
        if let Err(why) = frame.check_history(id, &bars, from_ns, warmup) {
            bail_invalid!("{why}");
        }
        let asked = bars
            .iter()
            .filter(|b| from_ns.is_none_or(|from| b.open_ts_ns >= from))
            .count();
        if asked < 5 {
            bail!("insufficient bars for backtest on {id}: got {asked}");
        }
        if let Some(unit) = bars[0].instrument.unit() {
            *id = id.clone().with_unit(unit);
        }
        if let Some(source) = query.source {
            missing_days.extend(super::bhavcopy::missing_for(
                source, &vault, id, from_ns, to_ns,
            )?);
        }
        events.extend(bars.into_iter().map(MarketEvent::Bar));
    }
    // Again, now that the price feed has named the currencies the symbols leave open.
    let (base_cost_model, base_currency) =
        one_market(&ids, cfg)?.context("the currency of the symbols is not known")?;
    // Each share has the dividends of the source of its prices.
    let vault_of = |id: &InstrumentId| {
        let took_over = instead.iter().any(|i| i.symbol == id.to_string());
        let backup = router.backup();
        backup.map_or(&vault, |backup| backup.vault_of(&vault, took_over))
    };
    // Yahoo's dividends are in the units of Yahoo's prices, so they do not fit other files.
    let has_dividends = query.no_dividends().is_none();
    let mut dividends =
        DividendSet::new(args.dividends && has_dividends && !is_crypto(&base_cost_model));
    // Bars that end together keep the order in which the symbols were given, so that the result does
    // not depend on their names. Results with `--fill close` are kept as they were, by name.
    events.sort_by_key(|e| {
        let by_name = args.fill_timing == FillTiming::SameClose;
        (e.ts_ns(), by_name.then(|| e.instrument().to_string()))
    });
    let (earlier, events) = split_warmup(events, first_ns, warmup);
    if dividends.counted {
        for id in ids.iter().filter(|id| !id.is_crypto_pair()) {
            let (known, complete) = saved_dividends(vault_of(id), id, kind, &bars_of(id, &events))?;
            dividends.add(id, known, complete);
        }
    }
    let own_figures = figures::Own::needed_by(&specs)?;
    let edgar = figures::edgar(cfg.sec_contact.as_deref())?;
    let sources = figures::Sources {
        feed: &router,
        edgar: edgar.as_ref(),
        own: &own_figures,
        cache: figures::cache(),
        now_ns: history::now_ns(),
    };
    let (mut about_references, mut kept) = (Vec::new(), Vec::new());
    for (spec, name) in specs.iter_mut().zip(args.strategies()) {
        let loaded = references::load(spec.clone(), &router, &vault, frame, &events)
            .await
            .with_context(|| format!("failed to load strategy `{name}`"))?;
        kept.push(loaded.may_be_saved(&instead));
        *spec = loaded.spec;
        for bar in loaded.unofficial {
            // Several strategies can look at the same symbol.
            if !unofficial_closes.contains(&bar) {
                unofficial_closes.push(bar);
            }
        }
        let mut warnings = loaded.warnings;
        let names = spec.figure_names()?;
        if names.contains(&"dividend_yield")
            && let Some(why) = query.no_dividends()
        {
            bail_invalid!("`{name}` looks at dividends, and they are not known here: {why}");
        }
        if !names.is_empty() {
            let all = [&earlier[..], &events[..]].concat();
            let bars: Vec<Vec<Bar>> = ids.iter().map(|id| bars_of(id, &all)).collect();
            let shares = ids
                .iter()
                .zip(&bars)
                .map(|(id, bars)| (id, &bars[..], vault_of(id)));
            let (known, about) = figures::load(spec.clone(), kind, shares, &sources).await?;
            *spec = known;
            warnings.extend(about.warnings());
        }
        about_references.push(warnings);
    }
    let ready = period_count(&earlier);
    let replay_cfg = ReplayConfig {
        initial_cash: match args.cash {
            Some(cash) => Money::new(cash, base_currency),
            None => cfg.starting_cash.of(base_currency),
        },
        cost_model: base_cost_model,
        risk_limits: cfg.risk,
        allow_short: false,
        fill_timing: args.fill_timing,
        fill_model: args.fill_model,
        dividends,
    };
    let index = report::index_bars(
        &router,
        &vault,
        &ids,
        frame,
        &events,
        replay_cfg.dividends.is_total_return(),
        &mut unofficial_closes,
    )
    .await;
    // The other formats have them in the result.
    if format == OutputFormat::Csv {
        for bar in &unofficial_closes {
            eprintln!("note: {}", unofficial_text(bar));
        }
        for one in &instead {
            eprintln!("note: {}", one.text());
        }
    }
    let symbols: Vec<String> = ids.iter().map(ToString::to_string).collect();
    // Handle parameter grid search (`--grid` or `[grid]` block in TOML strategy).
    let active_grid = if args.others.is_empty() {
        match &args.grid {
            Some(raw) => Some(
                stockwise_engine::GridSpec::parse(raw).context("invalid `--grid` specification")?,
            ),
            None => specs[0].grid.clone(),
        }
    } else if args.grid.is_some() {
        bail_invalid!("`--grid` sweeps one strategy at a time; leave out extra strategies");
    } else {
        None
    };
    if let Some(grid_spec) = active_grid {
        let base_spec = &specs[0];
        if let Some(threshold) = args.max_pbo
            && (!threshold.is_finite() || !(0.0..=1.0).contains(&threshold))
        {
            bail_invalid!("`--max-pbo` must be between 0.0 and 1.0; got {threshold}");
        }
        let grid_cfg = stockwise_engine::GridConfig {
            cpcv: true,
            max_pbo: args.max_pbo,
            max_combinations: stockwise_engine::DEFAULT_MAX_GRID_COMBINATIONS,
            walkforward: args.walkforward,
        };
        let eval = stockwise_engine::run_grid_search(
            base_spec,
            &grid_spec,
            &earlier,
            &events,
            &replay_cfg,
            &grid_cfg,
            |done, total| {
                if format == OutputFormat::Human && (done == total || done.is_multiple_of(10)) {
                    eprint!("\rgrid: {done}/{total} combinations evaluated...");
                }
            },
        )
        .with_context(|| format!("grid search failed for `{}`", base_spec.name))?;
        if format == OutputFormat::Human {
            eprintln!();
        }
        let now = chrono::Utc::now().timestamp();
        let yearly = bars_per_year(&events).sqrt();
        let config = base_spec.config(&replay_cfg)?;
        let run = report::Run::new(args, ids.clone(), base_spec.clone(), config, frame, &events);
        let source = report::source_name(query, &ids, &instead);
        let last_bar = report::last_bar(frame, &events);
        let mut warnings = not_adjusted.clone();
        warnings.extend(about_references.into_iter().next().unwrap_or_default());
        let best_idx = eval.report.best_luck_adjusted_index;
        let assessment = assess(
            &eval.runs[best_idx].1,
            &events,
            &replay_cfg,
            index,
            base_spec.warmup_bars(),
            ready,
            warnings.clone(),
        )?;
        let shared_warmup = eval
            .runs
            .iter()
            .map(|(s, _)| s.warmup_bars())
            .max()
            .unwrap_or(0)
            .saturating_sub(ready);
        let tested_before = super::grid::note_default(
            cfg.test_log,
            &eval.runs,
            &run,
            super::grid::GridLogMeta {
                kept: kept[0],
                assessment: &assessment,
                source: &source,
                cold: shared_warmup,
                yearly,
                now,
            },
        );
        let output = super::grid::GridOutput {
            strategy: base_spec.name.clone(),
            symbol: symbols.join(","),
            source,
            last_bar,
            report: eval.report,
            tested_before,
            warnings,
        };
        // In `--json` mode, stdout carries the single JSON report (with `rejected: true`)
        // and stderr carries only the `{"error":{"code":"rejected",...}}` object on exit 1.
        super::grid::emit(&output, &run, format, args.report.as_deref())?;
        if output.report.rejected {
            bail_rejected!(
                "{}",
                output
                    .report
                    .rejection_reason
                    .as_deref()
                    .unwrap_or("grid PBO exceeded --max-pbo")
            );
        }
        return Ok(());
    }
    let mut outputs = Vec::with_capacity(specs.len());
    for ((spec, name), about) in specs.iter().zip(args.strategies()).zip(about_references) {
        let ground = (&earlier[..], &events[..], &replay_cfg);
        let mut output = test_strategy(spec, name, ground, args, index.clone())?;
        output.symbol = symbols.join(",");
        output.breakdown = breakdown(&output.result, &ids, &events)?;
        output.source = report::source_name(query, &ids, &instead);
        output.instead.clone_from(&instead);
        output.last_bar = report::last_bar(frame, &events);
        output.missing_days.clone_from(&missing_days);
        output.unofficial_closes.clone_from(&unofficial_closes);
        output.assessment.warnings.extend(not_adjusted.clone());
        output.assessment.warnings.extend(about);
        let chosen_later = query
            .file
            .as_ref()
            .zip(first_day(&events))
            .and_then(|(file, first)| file.chosen_later(first));
        output.assessment.warnings.extend(chosen_later);
        outputs.push(output);
    }
    let now = chrono::Utc::now().timestamp();
    let yearly = bars_per_year(&events).sqrt();
    let config = specs[0].config(&replay_cfg)?;
    let run = report::Run::new(args, ids, specs[0].clone(), config, frame, &events);
    let note = |outputs: &[BacktestOutput], cold| {
        let scale = (cold, yearly);
        let noted = || tested::note(&tested::log(), &specs, outputs, &kept, &run, scale, now);
        cfg.test_log.then(noted).flatten()
    };
    if !args.others.is_empty() {
        let cv = if args.cpcv {
            let tried = run_cpcv_all(&specs, &earlier, &events, &replay_cfg);
            Some(tried.context("cross-validation failed")?)
        } else {
            None
        };
        let cold = warmup.saturating_sub(ready);
        let before = note(&outputs, cold);
        let mut comparison = Comparison::new(outputs, cold, cv);
        comparison.tested_before = before;
        return compare::emit(&comparison, &run, format);
    }
    let before = note(&outputs, 0);
    let mut output = outputs.swap_remove(0);
    output.tested_before = before;
    report::emit(&output, &run, format)?;
    last_test::save(&last_test::path(), &output, kept[0], &run, now);
    Ok(())
}

/// Test the strategy called `name` on the command line over `events`, after showing it the `earlier`
/// ones. The settings around it are only cross-validated when it is the only one: several are one choice.
fn test_strategy(
    spec: &TomlStrategySpec,
    name: &str,
    (earlier, events, replay_cfg): (&[MarketEvent], &[MarketEvent], &ReplayConfig),
    args: &report::BacktestArgs,
    index: Result<Vec<Bar>, String>,
) -> Result<BacktestOutput> {
    let alone = args.others.is_empty();
    let replay_cfg = &spec.config(replay_cfg)?;
    let mut cal_warnings = Vec::new();
    let owned_spec;
    let spec = if spec.has_earnings_guardrail() && spec.earnings.is_none() {
        let (cal, warnings) = stockwise_engine::EarningsCalendar::load_default_checked();
        cal_warnings.extend(warnings);
        let missing = cal.missing_symbols(spec.symbols.iter());
        if !missing.is_empty() {
            let names: Vec<String> = missing.iter().map(ToString::to_string).collect();
            let setting = match (spec.avoid_earnings_days, spec.exit_before_earnings_days) {
                (Some(_), Some(_)) => "avoid_earnings_days and exit_before_earnings_days",
                (Some(_), None) => "avoid_earnings_days",
                (None, Some(_)) => "exit_before_earnings_days",
                (None, None) => "earnings guardrails",
            };
            cal_warnings.push(format!(
                "earnings dates unavailable for {}; {setting} did not guard them",
                names.join(", ")
            ));
        }
        owned_spec = spec.clone().with_earnings(std::sync::Arc::new(cal));
        &owned_spec
    } else {
        spec
    };
    let mut strat = spec
        .build_warm(earlier, replay_cfg.initial_cash)
        .with_context(|| format!("failed to load strategy `{name}`"))?;
    let result = run_replay_after(strat.as_mut(), earlier, events, replay_cfg)
        .with_context(|| format!("backtest replay failed for `{name}`"))?;
    let earnings_details: Vec<String> = strat
        .earnings_blocks()
        .into_iter()
        .map(|b| format!("{} on {}: {}", b.instrument, b.date, b.reason))
        .collect();
    let warnings = [
        cal_warnings,
        strat.warnings(),
        strat.left_out(),
        earnings_details,
    ]
    .concat();
    for warning in &warnings {
        if alone {
            eprintln!("warning: {warning}");
        } else {
            eprintln!("warning: {}: {warning}", strat.name());
        }
    }

    let wf = if args.walkforward {
        let days = period_count(events);
        if days < 40 {
            bail_invalid!("`--walkforward` requires at least 40 bars per symbol; got {days}");
        }
        let test = (days / 5).max(10);
        Some(run_walk_forward(
            &[earlier, events].concat(),
            earlier.len(),
            (days / 2).max(20),
            test,
            test,
            replay_cfg,
            |before| spec.build_warm(before, replay_cfg.initial_cash),
        )?)
    } else {
        None
    };

    let mc = args.monte_carlo.and_then(|iters| {
        let rets = result.period_returns();
        monte_carlo_bootstrap(rets.get(1..)?, iters as usize, 42)
    });

    let cv = if args.cpcv && alone {
        Some(
            run_cpcv(spec, earlier, events, replay_cfg)
                .with_context(|| format!("cross-validation failed for `{name}`"))?,
        )
    } else {
        None
    };

    let warmup = spec.warmup_bars();
    let mut assessment = assess(
        &result,
        events,
        replay_cfg,
        index,
        warmup,
        period_count(earlier),
        warnings,
    )?;
    let cold = cold_symbols(earlier, events, warmup);
    assessment.warnings.extend(cold.iter().map(|(id, bars)| {
        format!(
            "the strategy needs {warmup} bars before its first signal and {id} has {bars} from before \
             the test, so its averages start cold and its signals can come late"
        )
    }));
    if let Some(why) = args.query.no_dividends() {
        report::explain_no_dividends(&mut assessment, &why);
    }
    let loss_limit = loss_limit_effect(spec, &result, earlier, events, replay_cfg)
        .with_context(|| format!("the test of `{name}` without its loss limit failed"))?;
    Ok(BacktestOutput {
        symbol: String::new(),
        symbols_file: args.query.file.as_ref().map(|f| f.name().to_string()),
        source: String::new(),
        instead: Vec::new(),
        last_bar: String::new(),
        missing_days: Vec::new(),
        unofficial_closes: Vec::new(),
        bars: events.len(),
        result,
        walk_forward: wf,
        monte_carlo: mc,
        cpcv: cv,
        tested_before: None,
        breakdown: Default::default(),
        loss_limit,
        assessment,
    })
}

/// Execute `stockwise venue login <VENUE>` reading credential JSON from stdin (never argv).
pub fn run_venue_login(
    venue_id: &str,
    config: Option<&std::path::Path>,
    format: OutputFormat,
) -> Result<()> {
    let id = venue_id.trim().to_ascii_lowercase();
    let catalog = build_venue_catalog();
    // Not a venue of the catalog, which the MCP server lists: AI apps have nothing to do with it.
    let meta = catalog.iter().find(|m| m.id == id);
    if meta.is_none() && id != massive::ID {
        bail!("unknown venue `{venue_id}`");
    }
    if meta.is_some_and(|m| !m.requires_auth) {
        println!("venue `{id}` is keyless and requires no login credentials.");
        return Ok(());
    }
    let openalgo_url = match id.as_str() {
        "openalgo" => Some(super::openalgo::announce_url(config, format)?),
        _ => None,
    };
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
    let pinned;
    let trimmed = match &openalgo_url {
        Some(url) => {
            pinned = super::openalgo::pin_url(url, trimmed)?;
            pinned.as_str()
        }
        None => trimmed,
    };
    // Validate venue-specific credential schema offline before overwriting OS keyring.
    if id == massive::ID {
        let mem = stockwise_venues::MemoryKeyring::new();
        mem.set(&venue_account_key(&id), trimmed)?;
        let read: stockwise_venues::MassiveCredentials =
            stockwise_venues::load_credentials(&id, &mem)?;
        if !read.api_key.is_real() {
            bail_invalid!("credentials must be a JSON object such as {{\"api_key\": \"...\"}}");
        }
    }
    if let Some(meta) = meta.filter(|m| m.supports_execution || openalgo_url.is_some()) {
        let mem = stockwise_venues::MemoryKeyring::new();
        mem.set(&venue_account_key(&id), trimmed)?;
        open_execution_venue(&id, &mem, meta.supports_paper)
            .with_context(|| format!("invalid credential schema for venue `{id}`"))?;
    }
    let kr = OsKeyring;
    kr.available().context("OS keyring unavailable")?;
    session::store_credentials(&id, trimmed, &kr, chrono::Utc::now())
        .context("failed storing credentials in OS keyring")?;
    println!("stored credentials for `{id}` in {}", kr.name());
    if let Some(note) = session::flush_note(&id) {
        println!("{note}.");
    }
    Ok(())
}

/// Exchange a Zerodha Kite `request_token` (JSON read from stdin, never argv) for a daily
/// `access_token` and save `{api_key, access_token, api_secret}` + `:saved_at` in the OS keyring.
pub async fn run_venue_login_exchange(venue_id: &str, format: OutputFormat) -> Result<()> {
    let id = venue_id.trim().to_ascii_lowercase();
    if id != "zerodha" {
        bail_invalid!("`--exchange` is only supported for `zerodha`, not `{venue_id}`");
    }
    if format != OutputFormat::Json {
        eprintln!(
            "Paste JSON {{\"api_key\": \"...\", \"request_token\": \"...\", \"api_secret\": \"...\"}} \
             then press Ctrl+D (stored in OS keyring):"
        );
    }
    let mut buf = String::new();
    std::io::stdin()
        .read_to_string(&mut buf)
        .context("failed reading session exchange JSON from stdin")?;
    let trimmed = buf.trim();
    if trimmed.is_empty() {
        bail_invalid!("no credentials provided on stdin");
    }
    let val: serde_json::Value = serde_json::from_str(trimmed)
        .map_err(|_| anyhow::anyhow!("session exchange input must be valid JSON"))?;
    let field = |name: &str| {
        val.get(name)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let (Some(api_key), Some(request_token), Some(api_secret)) = (
        field("api_key"),
        field("request_token"),
        field("api_secret"),
    ) else {
        bail_invalid!(
            "expected JSON object with non-empty `api_key`, `request_token`, and `api_secret`"
        );
    };
    let kr = OsKeyring;
    kr.available().context("OS keyring unavailable")?;
    let session_data = stockwise_venues::exchange_request_token(api_key, request_token, api_secret)
        .await
        .context("failed exchanging Zerodha request token")?;
    let blob = session_data.to_credential_json();
    session::store_credentials("zerodha", &blob, &kr, chrono::Utc::now())
        .context("failed storing credentials in OS keyring")?;
    let status = crate::cli::CommandStatus {
        command: "venue",
        status: "ok",
        mode: "paper".to_string(),
        detail: format!(
            "exchanged and stored Zerodha session in {}. {}",
            kr.name(),
            session::ZERODHA_FLUSH_WINDOW
        ),
        symbols: vec![],
    };
    crate::cli::emit_status(format, &status)
}

/// Execute `stockwise venue test <VENUE>` probing real feed/keyring connectivity.
pub async fn run_venue_test(
    venue_id: &str,
    config: Option<&std::path::Path>,
    format: OutputFormat,
) -> Result<()> {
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
        massive::ID => match Backup::new(&paper::vault_dir()).check().await {
            Ok((day, close)) => (
                true,
                format!("authenticated `massive`: AAPL closed at {close} on {day}"),
            ),
            Err(e) => (false, format!("{e}")),
        },
        "openalgo" => return super::openalgo::test(config, format).await,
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

/// Settings for launching the live terminal desk.
pub struct Desk<'a> {
    /// `--config` path, whose risk limits are read again while the desk is open.
    pub config: Option<&'a std::path::Path>,
    /// Effective symbols resolved from `-w` or the merged watchlists.
    pub symbols: &'a [String],
    /// `[[groups]]` from `stockwise.toml`, before `watchlists.json` is merged.
    pub settings_lists: Vec<stockwise_types::watchlists::Watchlist>,
}

/// Launch the live terminal desk.
pub async fn run_tui(cfg: &WorkspaceConfig, desk: Desk<'_>, changes: Vec<String>) -> Result<()> {
    if !std::io::stdout().is_terminal() {
        bail_invalid!(
            "the desk needs an interactive terminal; use `stockwise watch` to print quotes"
        );
    }
    let mut state = desk_state(cfg, desk.symbols)?;
    // One line is all there is. The other command lists the rest.
    let mut held_note = changes.first().map(|first| match changes.len() {
        1 => first.clone(),
        n => format!("{n} notes on splits, see `stockwise watch --portfolio`: {first}"),
    });
    match broker::quantities(cfg).await {
        Some(Ok(held)) if !held.is_empty() => state.add_broker_group("OpenAlgo", held),
        Some(Ok(_)) if held_note.is_some() => {}
        Some(Ok(_)) => held_note = Some("OpenAlgo reports no holdings".to_string()),
        Some(Err(why)) => held_note = Some(format!("OpenAlgo holdings are not shown: {why}")),
        None => {}
    }
    if let Some(note) = held_note {
        state.status_line = note;
    }
    #[cfg(feature = "personal")]
    if let Some(alert) = super::ipo::tui_lockin_summary() {
        state.persistent_note = Some(alert);
    }
    add_trades(&mut state);
    let router = KeylessRouter::new().context("failed to initialize keyless feed router")?;
    let paper_path = paper::db_path();
    state.account = account::label();
    // Ensure default paper cash is seeded before opening the desk.
    let _ = paper::open_account(cfg)?;
    let risk = super::risk::live(cfg, desk.config);
    let watchlists = Some(stockwise_tui::WatchlistSource {
        path: stockwise_types::watchlists::path(),
        settings: desk.settings_lists,
    });
    stockwise_tui::run_desk(
        state,
        router,
        risk,
        paper_path,
        cfg.starting_cash.clone(),
        watchlists,
        stockwise_tui::SavedLogs {
            signals: super::signals::log_path(),
            screens: super::screens::log_path(),
        },
    )
    .await
}

/// Give the chart the imported trades and the names of the strategies. A damaged file must not keep the desk
/// from opening: it is told instead.
fn add_trades(state: &mut stockwise_tui::DeskState) {
    match super::holdings::folder().and_then(|folder| super::holdings::chart_trades(&folder)) {
        Ok(trades) => state.own_trades = trades,
        Err(e) => state.status_line = format!("Your imported trades are not on the chart: {e:#}"),
    }
    let runs = super::run_log::read_all(&super::run_log::dir_beside(&paper::db_path()));
    let names = runs.into_iter().flatten().map(|run| run.settings.name);
    state.strategies = names.collect();
}

/// The desk as it opens, before any quote. `symbols` holds the configured symbols unless
/// others were asked for on the command line.
pub(super) fn desk_state(
    cfg: &WorkspaceConfig,
    symbols: &[String],
) -> Result<stockwise_tui::DeskState> {
    let group = |name: &str, ids| stockwise_tui::WatchGroupState::new(name, ids);
    let ids = parse_ids(&default_symbols_or_fallback(symbols))?;
    let configured = cfg.all_watch_symbols();
    let typed = configured.is_empty() || ids != configured;
    let groups = if typed {
        vec![group("watch", ids)]
    } else {
        cfg.groups
            .iter()
            .map(|g| group(&g.name, g.watch.clone()))
            .collect()
    };

    let declared = super::portfolio::declared_positions(cfg);
    let mut state = stockwise_tui::DeskState::new(groups, cfg.currency, cfg.refresh_ms);
    state.charges = cfg.charges;
    state.risk_limits = Some(cfg.risk);
    let risk_values: Vec<_> = declared
        .iter()
        .filter_map(|pos| {
            let qty = pos.net_qty();
            let cost = pos.checked_avg_unit_cost().ok().flatten()?;
            let val = qty.checked_mul(cost)?;
            let curr = pos.instrument.quote_currency().unwrap_or(pos.currency);
            (val > rust_decimal::Decimal::ZERO).then(|| (pos.instrument.clone(), curr, val))
        })
        .collect();
    if !risk_values.is_empty() {
        let vault_root = stockwise_vault::Vault::default_dir();
        let holdings_dir = super::holdings::folder().ok();
        state.risk_report = Some(super::holdings::risk::report_from_values(
            &risk_values,
            cfg,
            Some(&vault_root),
            holdings_dir.as_deref(),
        ));
    }
    state.declared_positions = declared;
    state.typed_group = typed.then_some(0);
    state.sync_positions();
    state.holidays = cfg.holidays.clone();
    state.earnings = std::sync::Arc::new(stockwise_engine::EarningsCalendar::load_default());
    Ok(state)
}

/// Launch the 20-tool `rmcp` MCP server (`stdio` or loopback-only streamable HTTP).
///
/// `config` is the `--config` file, which is read again for each order. `real` is the settings file in use, if
/// this server may show the user's real shares when that says so.
pub async fn run_mcp(
    cfg: &WorkspaceConfig,
    (config, real): (Option<&std::path::Path>, Option<std::path::PathBuf>),
    watch: &[String],
    settings_lists: Vec<stockwise_types::watchlists::Watchlist>,
    transport: &str,
    port: Option<u16>,
    read_only: bool,
) -> Result<()> {
    let (settings, file) = (cfg.clone(), config.map(std::path::Path::to_path_buf));
    let compare = move |asked| -> stockwise_mcp::Compared {
        // As they are now, like the command. While they cannot be read, those of the start.
        let now = super::load_config(file.as_deref());
        let settings = now.unwrap_or_else(|_| settings.clone());
        Box::pin(async move {
            let compared = super::run_compare::for_ai(&settings, asked).await;
            compared.map_err(|e| super::error::for_ai(&e))
        })
    };
    let (settings, file) = (cfg.clone(), config.map(std::path::Path::to_path_buf));
    let signals = move |asked| -> stockwise_mcp::Compared {
        let now = super::load_config(file.as_deref());
        let settings = now.unwrap_or_else(|_| settings.clone());
        Box::pin(async move {
            let answer = super::signals::answer_ai(&settings, asked).await;
            answer.map_err(|e| super::error::for_ai(&e))
        })
    };
    let mut server = stockwise_mcp::StockWiseMcpServer::new(mcp_context(cfg, config))
        .with_watchlists(stockwise_mcp::WatchlistStore::new(
            stockwise_types::watchlists::path(),
            settings_lists,
        ))
        .comparing_runs(std::sync::Arc::new(compare))
        .reading_signals(std::sync::Arc::new(signals))
        .in_account(account::label())
        .streaming(stockwise_mcp::StreamSettings {
            watch: parse_ids(&default_symbols_or_fallback(watch))?,
            ..Default::default()
        });
    // `order confirm` knows of no paper account, so orders for it are prepared in the usual one only.
    let usual = account::current().name.is_none();
    if cfg.practice_orders.alpaca && transport == "stdio" && usual {
        server = server.staging();
    }
    if let Some(file) = real.filter(|_| cfg.ai_apps.real_holdings) {
        if WorkspaceConfig::shows_real_holdings(&file) {
            server = server.showing_real_shares(real_shares(cfg, file));
        } else {
            eprintln!(
                "note: `real_holdings` under `[ai_apps]` counts only in the `config.toml` of your settings folder, \
                 so it is off here"
            );
        }
    }
    if read_only {
        server = server.reading_only();
    }
    match transport {
        "stdio" => stockwise_mcp::serve_stdio(server).await,
        "http" => stockwise_mcp::serve_http(server, port.unwrap_or(8787)).await,
        other => bail_invalid!("unsupported MCP transport `{other}`: expected `stdio` or `http`"),
    }
}

/// The user's real shares for an AI app, for as long as `file` allows it.
fn real_shares(cfg: &WorkspaceConfig, file: std::path::PathBuf) -> stockwise_mcp::RealShares {
    let (cfg, used) = (cfg.clone(), file.clone());
    stockwise_mcp::RealShares {
        allowed: std::sync::Arc::new(move || WorkspaceConfig::shows_real_holdings(&file)),
        read: std::sync::Arc::new(move |asked| -> stockwise_mcp::Compared {
            // Holdings can be typed in the settings, so those of now.
            let now = WorkspaceConfig::load_from_path(&used);
            let cfg = now.unwrap_or_else(|_| cfg.clone());
            Box::pin(async move { super::real_for_ai::answer(&cfg, asked).await })
        }),
    }
}

/// What the AI server's tools work with.
pub(super) fn mcp_context(
    cfg: &WorkspaceConfig,
    config: Option<&std::path::Path>,
) -> stockwise_mcp::McpContext {
    let risk = super::risk::RiskSource::new(config, None).starting_from(cfg.risk);
    let router = KeylessRouter::new().ok();
    stockwise_mcp::McpContext {
        vault_dir: paper::vault_dir(),
        paper_db_path: paper::db_path(),
        default_currency: cfg.currency,
        starting_cash: cfg.starting_cash.clone(),
        charges: cfg.charges,
        risk_limits: cfg.risk,
        risk_source: Some(std::sync::Arc::new(move || risk.current())),
        test_log: cfg.test_log.then(tested::log),
        allow_short: false,
        max_drawdown_pct: cfg.max_drawdown_pct,
        router,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    #[test]
    fn a_picked_share_without_saved_prices_is_not_exported() {
        let dir = std::env::temp_dir().join(format!("stockwise-export-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let vault = Vault::open(&dir).unwrap();
        let id: InstrumentId = "HDFCBANK.NS".parse().unwrap();
        for format in ["json", "csv"] {
            let err = export_text(&vault, &id, true, format).unwrap_err();
            let json = crate::cli::error::json_error(&err);
            assert!(json.contains("stockwise vault pull HDFCBANK.NS"), "{json}");
            assert!(json.contains("invalid_input"), "{json}");
            // A ticker that was typed keeps its empty export.
            assert!(export_text(&vault, &id, false, format).is_ok());
        }
        drop(vault);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    use stockwise_types::Price;

    #[test]
    fn symbols_of_one_currency_are_tested_together_each_with_its_own_charges() {
        let zerodha = WorkspaceConfig::load_from_str("charges = \"zerodha\"").unwrap();
        for (symbols, cfg, names) in [
            (["INFY.NS", "SBIN.BO"], &zerodha, "zerodha-delivery"),
            (
                ["SPY", "COINBASE:BTC-USD"],
                &zerodha,
                "us-zero and crypto-bps",
            ),
            (
                ["COINBASE:BTC-USD", "SPY"],
                &zerodha,
                "crypto-bps and us-zero",
            ),
        ] {
            let ids = parse_ids(&symbols.map(String::from)).unwrap();
            let (model, _) = one_market(&ids, cfg).unwrap().unwrap();
            assert_eq!((model.names().as_str(), model.each().len()), (names, 2));
            for id in &ids {
                assert_eq!(model.of(id), cfg.charges.for_instrument(id), "{id}");
            }
        }
    }

    #[test]
    fn symbols_of_two_currencies_are_refused_with_both_named() {
        let cfg = WorkspaceConfig::default();
        for (other, currency) in [("INFY.NS", "INR"), ("BINANCE:BTCUSDT", "USDT")] {
            let ids = parse_ids(&["SPY".into(), other.into()]).unwrap();
            let why = one_market(&ids, &cfg).unwrap_err().to_string();
            for part in ["cannot mix currencies", "SPY", "USD", other, currency] {
                assert!(why.contains(part), "{part}: {why}");
            }
        }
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
        assert_eq!(names, ["india", "us", "Holdings"]);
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

    #[test]
    fn symbols_typed_for_the_desk_stay_when_the_watchlists_change() {
        use stockwise_types::watchlists::Watchlist;
        let text = "[[groups]]\nname = 'india'\nwatch = ['RELIANCE.NS']\n";
        let cfg = WorkspaceConfig::load_from_str(text).unwrap();
        let lists = || {
            let of = |s: &str| vec![s.parse().unwrap()];
            // A saved list may have the name that the desk gives to typed symbols.
            vec![
                Watchlist::new("india", of("RELIANCE.NS")),
                Watchlist::new("watch", of("MSFT")),
            ]
        };
        let names = |state: &stockwise_tui::DeskState| -> Vec<String> {
            state.groups.iter().map(|g| g.name.clone()).collect()
        };
        let mut state = desk_state(&cfg, &["TCS.NS".to_string()]).unwrap();
        for _ in 0..2 {
            state.apply_watchlists(lists());
            assert_eq!(names(&state), ["watch", "india", "watch"]);
            assert_eq!(state.groups[0].symbols[0].symbol(), "TCS.NS");
            assert_eq!(state.active_group, 0);
        }
        // The list that is on screen stays there, not the typed symbols of the same name.
        state.active_group = 2;
        state.apply_watchlists(lists());
        assert_eq!(state.active_group, 2);

        // Without typed symbols the groups are the lists.
        let mut state = desk_state(&cfg, &["RELIANCE.NS".to_string()]).unwrap();
        state.apply_watchlists(lists());
        assert_eq!(names(&state), ["india", "watch"]);
    }

    #[test]
    fn a_test_on_weeks_begins_when_its_first_week_opens() {
        let price = Price::try_new(dec!(10)).unwrap();
        let at = |text: &str| -> i64 {
            let time: chrono::DateTime<chrono::Utc> = text.parse().unwrap();
            time.timestamp_nanos_opt().unwrap()
        };
        let week = stockwise_types::MarketEvent::Bar(stockwise_types::Bar {
            instrument: "AAPL".parse().unwrap(),
            open_ts_ns: at("2026-03-02T14:30:00Z"),
            close_ts_ns: at("2026-03-06T21:00:00Z"),
            open: price,
            high: price,
            low: price,
            close: price,
            volume: dec!(1),
        });
        let first = super::first_day(&[week]).unwrap();
        assert_eq!(first.to_string(), "2026-03-02");
        assert_eq!(super::first_day(&[]), None);
    }
}
