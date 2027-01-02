//! What `stockwise backtest` prints and saves.

use crate::cli::bhavcopy::MissingDays;
use crate::cli::error::bail_invalid;
use crate::cli::history::{self, BarQuery, Loaded};
use crate::cli::quotes::utc_time;
use crate::cli::{OutputFormat, csv_escape, report_html};
use anyhow::{Context, Result};
use chrono::{DateTime, Datelike};
use rust_decimal::Decimal;
use serde::Serialize;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use stockwise_bus::hours;
use stockwise_engine::benchmark::{
    Assessment, Benchmark, covers_window, display_money, index_name, market_index, timing_sentence,
    total_return_index,
};
use stockwise_engine::{
    Breakdown, CostModel, CpcvReport, CpcvTrial, FillModel, FillTiming, LockedOrder,
    LossLimitEffect, MonteCarloSummary, ReplayConfig, ReplayResult, StrategyKind, TestCommand,
    TestedBefore, TomlStrategySpec, VolumeEffects, WalkForwardReport, price_limit,
};
use stockwise_types::{Bar, Currency, InstrumentId, MarketEvent, Side, StartingCash};
use stockwise_vault::Vault;
use stockwise_venues::history::{day_of, session_date, unofficial_text};
use stockwise_venues::{Instead, MarketFeed, TimeFrame, quote_currency_known, route_venue};

/// Widest line of the text output, for a default terminal window.
const WIDTH: usize = 80;

/// Why some symbols are compared with no index.
pub(super) const NO_INDEX: &str = "there is no index to compare these symbols with";

/// Every report StockWise writes starts with this, so that it may replace it later.
pub(super) const GENERATOR: &str = "<meta name=\"generator\" content=\"StockWise";

/// `stockwise backtest` as typed.
#[derive(Debug, Clone)]
pub struct BacktestArgs {
    /// Built-in name or strategy file.
    pub strategy: String,
    /// More of them, to test side by side with the first.
    pub others: Vec<String>,
    /// Run walk-forward validation.
    pub walkforward: bool,
    /// Cross-validate nearby settings.
    pub cpcv: bool,
    /// Parameter grid specification for parallel sweep (`--grid`).
    pub grid: Option<String>,
    /// Maximum allowed PBO threshold (`--max-pbo`).
    pub max_pbo: Option<f64>,
    /// Bootstrap runs.
    pub monte_carlo: Option<u32>,
    /// The price at which orders fill.
    pub fill_timing: FillTiming,
    /// What the size of an order costs.
    pub fill_model: FillModel,
    /// Pay dividends to the shares held.
    pub dividends: bool,
    /// Size of each buy, instead of the strategy's own.
    pub size: Option<String>,
    /// Starting cash, instead of the one in the settings.
    pub cash: Option<Decimal>,
    /// Symbols, dates and bar size.
    pub query: BarQuery,
    /// Where to save the HTML page.
    pub report: Option<PathBuf>,
    /// Replace a file that StockWise did not write.
    pub force: bool,
}

impl BacktestArgs {
    /// All strategies, as typed.
    pub(super) fn strategies(&self) -> impl Iterator<Item = &str> {
        let others = self.others.iter().map(String::as_str);
        std::iter::once(self.strategy.as_str()).chain(others)
    }
}

/// Combined backtest report returned by `stockwise backtest`.
#[derive(Debug, Clone, Serialize)]
pub struct BacktestOutput {
    pub symbol: String,
    /// Name of the file that named the symbols.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbols_file: Option<String>,
    /// Where the prices are from: the feeds, the exchange whose daily files were asked for, or
    /// `own` for the user's own file. From [`source_name`].
    pub source: String,
    /// Symbols whose prices are all from another source, because the usual one failed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub instead: Vec<Instead>,
    /// The newest bar tested, from [`last_bar`].
    pub last_bar: String,
    /// Days left out because the exchange's files are not there.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing_days: Vec<MissingDays>,
    pub bars: usize,
    /// Last bars that close at the venue's last price, because the official close is not out yet.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unofficial_closes: Vec<Bar>,
    pub result: ReplayResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub walk_forward: Option<WalkForwardReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monte_carlo: Option<MonteCarloSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpcv: Option<CpcvReport>,
    /// How much was tested before on the same symbols. `None` when that is not logged, and for one of
    /// several strategies, which are counted together.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tested_before: Option<TestedBefore>,
    /// Months, shares and falls.
    pub breakdown: Breakdown,
    /// What `max_drawdown_pct` did. `None` without such a limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub loss_limit: Option<LossLimitEffect>,
    #[serde(flatten)]
    pub assessment: Assessment,
}

/// Name for machines of where the prices of `ids` are from. Those in `instead` have another source than
/// usual.
pub fn source_name(query: &BarQuery, ids: &[InstrumentId], instead: &[Instead]) -> String {
    if let Some(name) = query.source_name() {
        return name.into();
    }
    let mut names: Vec<&str> = Vec::new();
    for id in ids {
        let other = instead.iter().find(|i| i.symbol == id.to_string());
        let venue = other.map_or_else(|| route_venue(id), |i| i.source.as_str());
        if !names.contains(&venue) {
            names.push(venue);
        }
    }
    names.join(",")
}

/// Where the tested prices are from and how far they go, for a reader.
pub(super) fn prices_text(report: &BacktestOutput, run: &Run) -> String {
    format!(
        "{}, last bar {}",
        report_html::source(report, run),
        report.last_bar.replace('T', " ").replace('Z', " UTC")
    )
}

/// The day of the newest bar in `events`, or when it began (UTC) for bars shorter than a day.
pub fn last_bar(frame: TimeFrame, events: &[MarketEvent]) -> String {
    let bars = events.iter().filter_map(|e| match e {
        MarketEvent::Bar(bar) => Some(bar),
        _ => None,
    });
    let Some(last) = bars.max_by_key(|bar| bar.open_ts_ns) else {
        return String::new();
    };
    if frame.is_intraday() {
        utc_time(last.open_ts_ns)
    } else {
        session_date(&last.instrument, last.open_ts_ns)
    }
}

/// The settings behind a [`BacktestOutput`], for the reader and for repeating it.
#[derive(Debug, Clone)]
pub struct Run {
    pub(super) args: BacktestArgs,
    pub(super) ids: Vec<InstrumentId>,
    pub(super) spec: TomlStrategySpec,
    pub(super) config: ReplayConfig,
    pub(super) frame: TimeFrame,
    /// Open time of each bar by its close time: fills and equity carry the close, which for a
    /// saved daily bar can already be the next day.
    opens: BTreeMap<i64, i64>,
    /// The closes of each share by the time their bar opened, in the order of `ids`. Only for a page.
    pub(super) prices: Vec<(InstrumentId, Vec<(i64, Decimal)>)>,
}

fn closes(
    ids: &[InstrumentId],
    events: &[MarketEvent],
) -> Vec<(InstrumentId, Vec<(i64, Decimal)>)> {
    let mut all: BTreeMap<&InstrumentId, Vec<(i64, Decimal)>> = BTreeMap::new();
    for event in events {
        if let MarketEvent::Bar(bar) = event {
            let close = (bar.open_ts_ns, bar.close.as_decimal());
            all.entry(&bar.instrument).or_default().push(close);
        }
    }
    let mut own = |id: &InstrumentId| (id.clone(), all.remove(id).unwrap_or_default());
    ids.iter().map(&mut own).collect()
}

impl Run {
    /// Describe a finished replay of `events`.
    pub fn new(
        args: &BacktestArgs,
        ids: Vec<InstrumentId>,
        spec: TomlStrategySpec,
        config: ReplayConfig,
        frame: TimeFrame,
        events: &[MarketEvent],
    ) -> Self {
        let opens = events
            .iter()
            .filter_map(|e| match e {
                MarketEvent::Bar(bar) => Some((bar.close_ts_ns, bar.open_ts_ns)),
                _ => None,
            })
            .collect();
        Self {
            args: args.clone(),
            spec,
            config,
            frame,
            prices: match args.report {
                Some(_) => closes(&ids, events),
                None => Vec::new(),
            },
            ids,
            opens,
        }
    }

    /// Whether a date says which bar is meant.
    pub(super) fn by_date(&self) -> bool {
        !self.frame.is_intraday()
    }

    /// Open time of the bar that ended at `ts_ns`.
    pub(super) fn opened(&self, ts_ns: i64) -> i64 {
        self.opens.get(&ts_ns).copied().unwrap_or(ts_ns)
    }

    /// Day of a fill or equity point, with the time for bars shorter than a day.
    pub(super) fn when(&self, ts_ns: i64) -> String {
        let opened = self.opened(ts_ns);
        if self.by_date() {
            return self.day(opened);
        }
        DateTime::from_timestamp_nanos(opened)
            .format("%Y-%m-%d %H:%M")
            .to_string()
    }

    /// The day of the session that `ts_ns` falls in. With coins and shares together, the shares say where.
    fn day(&self, ts_ns: i64) -> String {
        let share = self.ids.iter().find(|id| !id.is_crypto_pair());
        match share.or(self.ids.first()) {
            Some(id) => session_date(id, ts_ns),
            None => day_of(ts_ns),
        }
    }

    /// First and last day tested.
    pub(super) fn period(&self) -> (String, String) {
        let day = |ts: Option<&i64>| self.day(ts.copied().unwrap_or(0));
        (
            day(self.opens.values().min()),
            day(match self.frame {
                // The day that ends the week, so that the same dates give the same weeks.
                TimeFrame::W1 => self.opens.keys().max(),
                _ => self.opens.values().max(),
            }),
        )
    }

    /// The day to ask for so that the same bars are tested. A week that ended before a holiday counts only when
    /// its last day was asked for too.
    fn last_day(&self) -> String {
        let last = self.opens.values().max().zip(self.ids.first());
        let last = last.and_then(|(open_ns, id)| self.frame.last_day(id, *open_ns));
        last.unwrap_or_else(|| self.period().1)
    }

    /// The year that the value at the close `ts_ns` belongs to. A week can begin in the year before.
    pub(super) fn year(&self, ts_ns: i64) -> i32 {
        let day_ns = match self.frame {
            TimeFrame::W1 => ts_ns,
            _ => self.opened(ts_ns),
        };
        // By the day at the exchange, like the months: in Sydney a session opens the evening before in UTC.
        self.ids.first().map_or_else(
            || DateTime::from_timestamp_nanos(day_ns).year(),
            |id| hours::session_date(id, day_ns).year(),
        )
    }

    pub(super) fn symbols(&self) -> Vec<String> {
        self.ids.iter().map(|id| short(&id.to_string())).collect()
    }

    pub(super) fn currency(&self) -> String {
        currency_label(&self.ids, self.config.initial_cash.currency)
    }

    /// The strategy as a file another person can save. The user's own text, comments included,
    /// when there is one; its path stays private.
    pub(super) fn strategy_text(&self) -> String {
        let own = std::fs::read_to_string(self.args.strategy.trim()).ok();
        let own = own.and_then(|text| {
            let file: TomlStrategySpec = toml::from_str(&text).ok()?;
            let limit = file.max_drawdown_pct.clone();
            // A file edited since the run would describe a different strategy.
            (self.sized(file).as_ref() == Some(&self.spec)).then(|| self.with_limit(text, limit))
        });
        own.unwrap_or_else(|| spec_toml(&self.spec))
    }

    /// `text` with the limit of this run, when a stricter one than its `limit` came from the settings.
    fn with_limit(&self, text: String, limit: Option<String>) -> String {
        let Some(used) = self
            .spec
            .max_drawdown_pct
            .as_ref()
            .filter(|_| limit != self.spec.max_drawdown_pct)
        else {
            return text;
        };
        let rest = text
            .lines()
            .filter(|line| !line.trim_start().starts_with("max_drawdown_pct"));
        let rest: Vec<&str> = rest.collect();
        // At the top, because a table can follow.
        format!(
            "max_drawdown_pct = {:?} # from the settings\n{}\n",
            used.trim(),
            rest.join("\n")
        )
    }

    /// `spec` with the `--size` and symbols of this run, which are part of the command and not of
    /// the file.
    fn sized(&self, spec: TomlStrategySpec) -> Option<TomlStrategySpec> {
        match &self.args.size {
            Some(size) => spec.with_size(size).ok(),
            None => Some(spec),
        }
        .map(|spec| TomlStrategySpec {
            references: self.spec.references.clone(),
            may_sell_short: self.spec.may_sell_short,
            bars: self.spec.bars,
            // It can be from the settings file.
            max_drawdown_pct: self.spec.max_drawdown_pct.clone(),
            ..spec.with_symbols(&self.ids)
        })
    }

    /// The command that repeats this run. A strategy file is named without its folder, because the
    /// command is on a page that can be passed on.
    pub(super) fn command(&self) -> String {
        let name = Path::new(self.args.strategy.trim())
            .file_name()
            .map_or_else(|| self.spec.name.clone(), |n| n.to_string_lossy().into());
        self.command_for(name)
    }

    /// The command that repeats this run with `strategy` alone.
    pub(super) fn command_for(&self, strategy: String) -> String {
        let args = &self.args;
        let first = self.opens.values().min().zip(self.ids.first());
        let cash = self.config.initial_cash.amount;
        let within_a_session = args.query.from.is_none()
            && first.is_some_and(|(open_ns, id)| self.frame.is_within_a_session(id, *open_ns));
        TestCommand {
            strategy,
            symbols: self.symbols(),
            from: (!within_a_session).then(|| self.period().0),
            to: self.last_day(),
            resolution: self.frame.name().into(),
            source: args.query.source.map(|source| source.name().into()),
            own_prices: args.query.own,
            fill_timing: args.fill_timing,
            fill_model: args.fill_model,
            dividends: args.dividends,
            size: args.size.clone(),
            // Also when it is from the settings, which may be others where the command is repeated.
            cash: Some(cash).filter(|cash| args.cash.is_some() || *cash != StartingCash::DEFAULT),
            walkforward: args.walkforward,
            cpcv: args.cpcv,
            monte_carlo: args.monte_carlo,
        }
        .text()
    }
}

/// A strategy file with the settings of `spec`.
fn spec_toml(spec: &TomlStrategySpec) -> String {
    let kind = match spec.kind {
        StrategyKind::SmaCross => "sma_cross",
        StrategyKind::RsiReversion => "rsi_reversion",
        StrategyKind::Breakout => "breakout",
        StrategyKind::Rules | StrategyKind::Rebalance => {
            return "# The strategy file was changed or removed after this run.\n".into();
        }
    };
    // JSON and TOML escape a quoted string the same way.
    let text = |s: &str| serde_json::Value::from(s).to_string();
    let mut out = format!("name = {}\nkind = \"{kind}\"\n", text(&spec.name));
    for (key, value) in [
        ("order_qty", &spec.order_qty),
        ("size", &spec.size),
        ("risk_per_trade", &spec.risk_per_trade),
        ("max_drawdown_pct", &spec.max_drawdown_pct),
    ] {
        if let Some(value) = value {
            out.push_str(&format!("{key} = {}\n", text(value)));
        }
    }
    let mut plain = spec.clone();
    // A rank can have spaces in it.
    let (max, rank) = (plain.max_positions.take(), plain.rank_by.take());
    if let Some(max) = max {
        out.push_str(&format!("max_positions = {max}\n"));
    }
    if let Some(rank) = rank {
        out.push_str(&format!("rank_by = {}\n", text(&rank)));
    }
    for setting in plain.params_label().split(' ') {
        if let Some((key, value)) = setting.split_once('=') {
            let quoted = [
                "trailing_stop_pct",
                "stop_loss_pct",
                "take_profit_pct",
                "side",
                "borrow_rate",
            ];
            let value = if quoted.contains(&key) {
                text(value)
            } else {
                value.to_string()
            };
            out.push_str(&format!("{key} = {value}\n"));
        }
    }
    out
}

/// A symbol as people write it: `AUTO:` only means that none was given.
pub(super) fn short(symbol: &str) -> String {
    symbol
        .split(',')
        .map(|s| s.strip_prefix("AUTO:").unwrap_or(s))
        .collect::<Vec<_>>()
        .join(",")
}

/// A replay keeps prices as quoted, so do not name a currency that is only the fallback.
fn currency_label(ids: &[InstrumentId], currency: Currency) -> String {
    if ids.iter().all(quote_currency_known) {
        currency.code().to_string()
    } else {
        "(quote currency)".to_string()
    }
}

/// Say that dividends are left out and `why`.
pub fn explain_no_dividends(assessment: &mut Assessment, why: &str) {
    if let Some(dividends) = &mut assessment.dividends {
        dividends.note = format!("Not counted: {why}, so holding shares is understated.");
    }
}

/// Bars of the market index for the dates of `events`, or why there are none. With `total_return`
/// the index that counts dividends comes first, if it goes back far enough.
pub async fn index_bars(
    feed: &dyn MarketFeed,
    vault: &Vault,
    ids: &[InstrumentId],
    frame: impl Into<TimeFrame>,
    events: &[MarketEvent],
    total_return: bool,
    unofficial: &mut Vec<Bar>,
) -> Result<Vec<Bar>, String> {
    let frame = frame.into();
    let known = ids.iter().all(quote_currency_known);
    let Some(symbol) = market_index(ids).filter(|_| known) else {
        return Err(NO_INDEX.into());
    };
    let opens = || {
        events.iter().filter_map(|e| match e {
            MarketEvent::Bar(bar) => Some(bar.open_ts_ns),
            _ => None,
        })
    };
    let last = frame.last_of(events);
    if let Some(better) = total_return_index(symbol).filter(|_| total_return)
        && let Ok(id) = better.parse()
        && let Ok(Loaded {
            bars,
            unofficial: late,
            ..
        }) =
            history::load_frame(None, None, feed, vault, &id, frame, opens().min(), last, 0).await
        && covers_window(&bars, events)
    {
        unofficial.extend(late);
        return Ok(bars);
    }
    let id = symbol.parse().map_err(|_| "bad index symbol".to_string())?;
    let Loaded {
        bars,
        unofficial: late,
        ..
    } = history::load_frame(None, None, feed, vault, &id, frame, opens().min(), last, 0)
        .await
        .map_err(|e| format!("the {} could not be loaded: {e:#}", index_name(symbol)))?;
    // An index that does not cover the backtest is left out of the report.
    if covers_window(&bars, events) {
        unofficial.extend(late);
    }
    Ok(bars)
}

/// Refuse a report path that cannot be written or holds something else, before any work is done.
pub fn check_target(path: &Path, force: bool) -> Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(dir) = parent
        && !dir.is_dir()
    {
        bail_invalid!(
            "cannot save the report: `{}` is not a folder",
            dir.display()
        );
    }
    if path.is_dir() {
        bail_invalid!("cannot save the report: `{}` is a folder", path.display());
    }
    if force || !path.exists() {
        return Ok(());
    }
    let mut start = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(1024).read_to_end(&mut start))
        .with_context(|| format!("cannot read `{}`", path.display()))?;
    if !String::from_utf8_lossy(&start).contains(GENERATOR) {
        bail_invalid!(
            "`{}` exists and is not a StockWise report; choose another name or add `--force`",
            path.display()
        );
    }
    Ok(())
}

/// Name the `--file` with the symbols where the output has no place for it.
pub(super) fn note_file(run: &Run, format: OutputFormat) {
    if let (Some(file), OutputFormat::Csv) = (&run.args.query.file, format) {
        eprintln!("note: symbols: {}", file.label());
    }
}

/// Print `output`, and save it when `--report` was given.
pub fn emit(output: &BacktestOutput, run: &Run, format: OutputFormat) -> Result<()> {
    // Saved first, so that closing a pager early does not lose the page.
    if let Some(path) = &run.args.report {
        check_target(path, run.args.force)?;
        std::fs::write(path, report_html::render(output, run)?)
            .with_context(|| format!("cannot write `{}`", path.display()))?;
    }
    note_file(run, format);
    if format != OutputFormat::Human {
        for missing in &output.missing_days {
            eprintln!("warning: {}", missing.text());
        }
    }
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(output)?),
        OutputFormat::Csv => print!("{}", csv(output)),
        OutputFormat::Human => print!("{}", human(output, run)),
    }
    if let Some(path) = &run.args.report {
        let saved = format!("Report saved to {}", path.display());
        if format == OutputFormat::Human {
            println!("{saved}");
        } else {
            eprintln!("{saved}");
        }
    }
    Ok(())
}

pub(super) const CSV_HEADER: &str = "symbol,strategy,bars,final_equity,total_return_pct,max_drawdown_pct,sharpe,trades,win_rate,total_fees,wf_folds,wf_oos_avg_pct,mc_p5_pct,mc_p50_pct,mc_p95_pct,cpcv_trials,cpcv_pbo,cpcv_oos_sharpe,cpcv_best_params,cpcv_best_dsr,trial_params,trial_return_pct,trial_sharpe,trial_fills,rejected_orders,top_reject_reason,open_orders,no_trades_reason,buy_hold_final_equity,buy_hold_return_pct,index_symbol,index_return_pct,time_in_market_pct,avg_cash_used_pct,dividends_counted,dividends_received,dividend_return_pct,buy_hold_dividends_received,index_includes_dividends,warnings,timing_confidence,slippage_model,max_volume_pct,volume_cut_orders,volume_unfilled_pct,strategies_compared,highest_sharpe_dsr,source,last_bar,settings_tested_before,all_tries_dsr,max_drawdown_limit_pct,limit_reached_on,return_without_limit_pct";

/// One summary row, then one row per cross-validated parameter set.
fn csv(report: &BacktestOutput) -> String {
    let cv = report.cpcv.as_ref();
    let mut out = format!(
        "{CSV_HEADER}\n{}\n",
        csv_row(report, cv, 1, None, report.tested_before.as_ref())
    );
    for trial in cv.iter().flat_map(|c| &c.trials) {
        out.push_str(&trial_csv_row(
            &report.symbol,
            &report.result.strategy,
            trial,
        ));
        out.push('\n');
    }
    out
}

/// The summary row of one of `compared` strategies. `deflated` is for the one with the highest Sharpe
/// ratio of several, and `before` counts the tests of earlier commands. New columns go at the end.
pub(super) fn csv_row(
    report: &BacktestOutput,
    cv: Option<&CpcvReport>,
    compared: usize,
    deflated: Option<f64>,
    before: Option<&TestedBefore>,
) -> String {
    let ratio = |v: Option<f64>| v.map(|v| format!("{v:.4}")).unwrap_or_default();
    let r = &report.result;
    let a = &report.assessment;
    let dividends = a.dividends.as_ref();
    let wf = report.walk_forward.as_ref();
    let mc = report.monte_carlo.as_ref();
    let bought = a.buy_and_hold.symbol.split(',').count() > a.buy_and_hold.not_bought.len();
    let held = bought.then_some(&a.buy_and_hold);
    let limit = report.loss_limit.as_ref();
    let cells = [
        csv_escape(&report.symbol),
        csv_escape(&r.strategy),
        report.bars.to_string(),
        r.final_equity.to_string(),
        format!("{:.4}", r.total_return_pct),
        format!("{:.4}", r.max_drawdown_pct),
        ratio(r.sharpe),
        r.trades.to_string(),
        ratio(r.win_rate),
        r.total_fees.to_string(),
        wf.map(|w| w.folds.len().to_string()).unwrap_or_default(),
        ratio(wf.map(|w| w.avg_oos_return_pct)),
        ratio(mc.map(|m| m.return_p5_pct)),
        ratio(mc.map(|m| m.return_p50_pct)),
        ratio(mc.map(|m| m.return_p95_pct)),
        cv.map(|c| c.trials.len().to_string()).unwrap_or_default(),
        ratio(cv.map(|c| c.pbo.pbo)),
        ratio(cv.map(|c| c.pbo.median_oos_sharpe)),
        cv.map(|c| csv_escape(&c.best_params)).unwrap_or_default(),
        ratio(cv.and_then(|c| c.best_dsr)),
        String::new(),
        String::new(),
        String::new(),
        String::new(),
        r.rejected_orders.to_string(),
        a.refused
            .first()
            .map(|top| csv_escape(&top.reason))
            .unwrap_or_default(),
        r.open_orders.len().to_string(),
        csv_escape(a.no_trades_reason.as_deref().unwrap_or_default()),
        held.map(|b| b.final_equity.to_string()).unwrap_or_default(),
        ratio(held.map(|b| b.total_return_pct)),
        a.index
            .as_ref()
            .map(|b| csv_escape(&b.symbol))
            .unwrap_or_default(),
        ratio(a.index.as_ref().map(|b| b.total_return_pct)),
        ratio(Some(a.exposure.time_in_market_pct)),
        ratio(Some(a.exposure.avg_cash_used_pct)),
        dividends.map(|d| d.counted.to_string()).unwrap_or_default(),
        dividends
            .map(|d| d.received.to_string())
            .unwrap_or_default(),
        ratio(dividends.map(|d| d.return_pct)),
        dividends
            .map(|d| d.buy_and_hold_received.to_string())
            .unwrap_or_default(),
        a.index
            .as_ref()
            .map(|b| b.includes_dividends.to_string())
            .unwrap_or_default(),
        csv_escape(&a.warnings.join("; ")),
        ratio(a.timing_confidence),
        r.fill_model.name().to_string(),
        match r.fill_model {
            FillModel::Fixed => String::new(),
            FillModel::SquareRoot { max_volume_pct, .. } => max_volume_pct.to_string(),
        },
        r.volume.cut.len().to_string(),
        r.volume
            .unfilled_pct()
            .map(|pct| format!("{pct:.4}"))
            .unwrap_or_default(),
        compared.to_string(),
        ratio(deflated),
        csv_escape(&report.source),
        report.last_bar.clone(),
        before.map(|b| b.settings.to_string()).unwrap_or_default(),
        ratio(before.and_then(|b| b.deflated_sharpe)),
        limit
            .map(|l| l.max_drawdown_pct.to_string())
            .unwrap_or_default(),
        limit.and_then(|l| l.reached_on.clone()).unwrap_or_default(),
        ratio(limit.map(|l| l.without_limit.total_return_pct)),
    ];
    cells.join(",")
}

pub(super) fn trial_csv_row(symbol: &str, strategy: &str, trial: &CpcvTrial) -> String {
    format!(
        "{},{}{}{},{:.4},{:.4},{}{}",
        csv_escape(symbol),
        csv_escape(strategy),
        // From `bars` to `cpcv_best_dsr`.
        ",".repeat(19),
        csv_escape(&trial.params),
        trial.total_return_pct,
        trial.sharpe,
        trial.fills,
        // From `rejected_orders` on.
        ",".repeat(30),
    )
}

/// `text` after `label`, wrapped to the terminal width and indented under its first word.
pub(super) fn row(label: &str, text: &str) -> String {
    let mut out = if label.is_empty() {
        " ".repeat(16)
    } else {
        format!("  {label:<13}:")
    };
    let mut used = out.len();
    for word in text.split_whitespace() {
        if used + 1 + word.chars().count() > WIDTH && used > 16 {
            out.push_str("\n                ");
            used = 16;
        }
        out.push(' ');
        out.push_str(word);
        used += 1 + word.chars().count();
    }
    out.push('\n');
    out
}

pub(super) const BUY_AND_HOLD: &str = "Buy and hold";

/// What the report compares, in order: name, percent return, largest drawdown, value, curve.
pub(super) struct Line<'a> {
    pub(super) name: String,
    pub(super) return_pct: f64,
    pub(super) drawdown_pct: f64,
    pub(super) value: rust_decimal::Decimal,
    pub(super) curve: &'a [(i64, rust_decimal::Decimal)],
}

pub(super) fn lines(output: &BacktestOutput) -> Vec<Line<'_>> {
    let r = &output.result;
    let of = |name: String, b| {
        let b: &Benchmark = b;
        Line {
            name,
            return_pct: b.total_return_pct,
            drawdown_pct: b.max_drawdown_pct,
            value: b.final_equity,
            curve: &b.equity_curve,
        }
    };
    let mut out = vec![Line {
        name: "This strategy".into(),
        return_pct: r.total_return_pct,
        drawdown_pct: r.max_drawdown_pct,
        value: r.final_equity,
        curve: &r.equity_curve,
    }];
    let held = &output.assessment.buy_and_hold;
    if held.symbol.split(',').count() > held.not_bought.len() {
        out.push(of(BUY_AND_HOLD.into(), held));
    }
    if let Some(index) = &output.assessment.index {
        out.push(of(index_name(&index.symbol).into(), index));
    }
    out
}

/// Which symbols buy and hold could not afford.
pub(super) fn not_bought_note(output: &BacktestOutput) -> Option<String> {
    let missing = &output.assessment.buy_and_hold.not_bought;
    (!missing.is_empty()).then(|| {
        let names: Vec<String> = missing.iter().map(|id| short(&id.to_string())).collect();
        format!(
            "Buy and hold could not buy {}: one share costs more than its part of the cash.",
            names.join(", ")
        )
    })
}

/// How a setting from [`stockwise_engine::benchmark::RefusedOrders`] is changed.
pub(super) fn setting_hint(setting: &str) -> String {
    let place = format!("`{setting}` under `[risk]` in stockwise.toml");
    match setting {
        "max_order_notional" | "max_position_weight_pct" => {
            format!("Lower the size in the strategy or with `--size`, or raise {place}.")
        }
        "kill_switch_armed" => format!("To trade again, set {place} to false."),
        _ => format!("The limit is {place}."),
    }
}

/// What each cost model charged, such as `us-zero 0.00, crypto-bps 12.30`. `None` when all symbols have the same.
pub(super) fn fees_by_model(result: &ReplayResult) -> Option<String> {
    let currency = result.initial_cash.currency;
    let paid = result.fees_by_model.iter();
    let each: Vec<String> = paid
        .map(|(name, fees)| format!("{name} {}", display_money(*fees, currency)))
        .collect();
    (!each.is_empty()).then(|| each.join(", "))
}

/// How days count on which only the coins of a test had prices. `None` when there was none.
pub(super) fn calendar_text(result: &ReplayResult) -> Option<String> {
    let days = result.coins_only.len();
    (days > 0).then(|| {
        format!(
            "only coins had a new price at {days} of {} closes, such as on weekends. These count for the drawdown. \
             For the Sharpe ratio and the other checks they are part of the next close of the shares",
            result.equity_curve.len()
        )
    })
}

/// The slippage model and what it does.
pub(super) fn slippage_text(output: &BacktestOutput, run: &Run) -> String {
    let of = |model: &CostModel| {
        let least = model.slippage_bps / rust_decimal::Decimal::ONE_HUNDRED;
        format!("{least}%")
    };
    let models = run.config.cost_model.each();
    let first = of(models[0]);
    let least = if models.iter().all(|model| of(model) == first) {
        first
    } else {
        // NSE and BSE can have two models of one name, which differ in the charge of the exchange alone.
        let mut each: Vec<String> = Vec::new();
        for model in models {
            let text = format!("{} ({})", of(model), model.name);
            if !each.contains(&text) {
                each.push(text);
            }
        }
        each.join(" or ")
    };
    match output.result.fill_model {
        FillModel::Fixed => format!("fixed: {least} for any size; every order fills whole"),
        FillModel::SquareRoot { max_volume_pct, .. } => format!(
            "square-root: {least} and more for larger orders, which get at most {}% of a bar's volume",
            max_volume_pct.normalize()
        ),
    }
}

/// What the volume did to the orders, one sentence each.
pub(super) fn volume_notes(output: &BacktestOutput, run: &Run) -> Vec<String> {
    let r = &output.result;
    let mut out = Vec::new();
    if let (FillModel::SquareRoot { max_volume_pct, .. }, Some(unfilled)) =
        (r.fill_model, r.volume.unfilled_pct())
    {
        let rest = match unfilled {
            pct if pct.is_zero() => "All of it filled on later bars".to_string(),
            pct if pct < rust_decimal::Decimal::new(1, 1) => {
                "Less than 0.1% of their value was cancelled or is still open".into()
            }
            pct => format!(
                "{}% of their value was cancelled or is still open",
                pct.round_dp(1).normalize()
            ),
        };
        let again = if run.spec.kind == StrategyKind::Rebalance && !unfilled.is_zero() {
            " A basket orders the rest again the next day, so shares can count more than once."
        } else {
            ""
        };
        out.push(format!(
            "{} order(s) wanted more than {}% of a bar's volume. {rest}.{again}",
            r.volume.cut.len(),
            max_volume_pct.normalize()
        ));
    }
    if r.volume.held_up > 0 {
        out.push(format!(
            "{} order(s) had to wait because nothing traded on a bar.",
            r.volume.held_up
        ));
    }
    out.extend(locked_text(&r.volume));
    if matches!(
        r.fill_model,
        FillModel::SquareRoot {
            price_limits: true,
            ..
        }
    ) && run.frame.name() != "1d"
        && run.ids.iter().any(price_limit::has_limits)
    {
        out.push(
            "Whether an Indian share was locked at its price limit is only known on daily bars."
                .into(),
        );
    }
    if r.volume.unsure_limits > 0 {
        out.push(format!(
            "{} fill(s) were on a day on which the Indian share had one price only, after a holiday or a missing day. \
             It may have been locked at its price limit, and then nobody could have traded.",
            r.volume.unsure_limits
        ));
    }
    if r.volume.estimated > 0 {
        out.push(format!(
            "{} fill(s) were on bars without a volume, so the usual volume was taken.",
            r.volume.estimated
        ));
    }
    if !r.volume.unknown.is_empty() {
        let names = r.volume.unknown.iter().map(|id| short(&id.to_string()));
        out.push(format!(
            "The volume of {} is not known, so orders filled whole at the fixed slippage.",
            names.collect::<Vec<_>>().join(", ")
        ));
    }
    out
}

/// Which orders met a day on which an Indian share was locked at its price limit.
fn locked_text(volume: &VolumeEffects) -> Option<String> {
    const SHOWN: usize = 5;
    let locked = &volume.locked;
    if locked.is_empty() {
        return None;
    }
    let one = |order: &LockedOrder| {
        let (what, limit) = match order.side {
            Side::Buy => ("buy", "upper"),
            Side::Sell => ("sale", "lower"),
        };
        let days = match order.days {
            1 => String::new(),
            n => format!(", {n} days"),
        };
        format!(
            "{what} of {} on {} ({limit} limit{days})",
            short(&order.instrument.to_string()),
            session_date(&order.instrument, order.since_ns)
        )
    };
    let mut names: Vec<_> = locked.iter().take(SHOWN).map(one).collect();
    if locked.len() > SHOWN {
        names.push(format!("and {} more", locked.len() - SHOWN));
    }
    Some(format!(
        "{} order(s) met a day on which the share was locked at its price limit, so nobody took the other side: {}. A \
         buy ends then, and a sale goes on.",
        locked.len(),
        names.join(", ")
    ))
}

/// What the borrowed shares of a strategy that sells short cost.
pub(super) fn short_text(output: &BacktestOutput) -> Option<String> {
    let short = output.result.short.as_ref()?;
    let currency = output.result.initial_cash.currency;
    let mut text = format!(
        "{} {} at {}% a year",
        display_money(short.borrow_cost, currency),
        currency.code(),
        short.borrow_rate_pct.normalize()
    );
    match short.forced_covers.len() {
        0 => {}
        n => text.push_str(&format!("; {n} position(s) had to be closed")),
    }
    Some(text)
}

/// What `max_drawdown_pct` did, and the result without it.
pub(super) fn loss_limit_text(limit: &LossLimitEffect) -> String {
    let pct = limit.max_drawdown_pct;
    let without = &limit.without_limit;
    match (&limit.reached_on, &limit.best_day, limit.lost_pct) {
        (Some(on), Some(best), Some(lost)) => format!(
            "reached on {on}: {lost}% below the best day, {best}, with `max_drawdown_pct` at {pct}. No position was opened \
             after that. Without the limit the return is {:.2}% and the largest drawdown {:.2}%. {}",
            without.total_return_pct, without.max_drawdown_pct, limit.note
        ),
        _ => format!("`max_drawdown_pct` is {pct} and was not reached, so it changed nothing."),
    }
}

/// Closed trades and what is still held.
pub(super) fn trades_text(output: &BacktestOutput) -> String {
    let r = &output.result;
    let open = output.assessment.exposure.open_positions;
    let mut text = format!("{} closed, {} at a profit", r.trades, r.winning_trades);
    if open > 0 {
        text.push_str(&format!("; {open} still open, valued at the last price"));
    }
    text
}

/// Each curve as one row of bars on a shared scale.
pub(super) fn sparklines(lines: &[Line<'_>]) -> String {
    use rust_decimal::prelude::ToPrimitive;
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    const COLUMNS: usize = 60;
    let rows: Vec<(&str, Vec<f64>)> = lines
        .iter()
        .filter(|l| l.curve.len() >= 2)
        .map(|l| {
            let last = l.curve.len() - 1;
            let at = |c: usize| l.curve[c * last / (COLUMNS - 1)].1.to_f64().unwrap_or(0.0);
            (l.name.as_str(), (0..COLUMNS).map(at).collect())
        })
        .collect();
    let all = || rows.iter().flat_map(|(_, v)| v.iter().copied());
    let (low, high) = (
        all().fold(f64::INFINITY, f64::min),
        all().fold(f64::NEG_INFINITY, f64::max),
    );
    if rows.is_empty() || high <= low {
        return String::new();
    }
    let mut out = String::from("  Value over the period, all on one scale:\n");
    for (name, values) in &rows {
        let bars: String = values
            .iter()
            .map(|v| BARS[((v - low) / (high - low) * 7.0).round() as usize])
            .collect();
        // The dividends part of an index name is in the table above.
        let name = name.split(" with").next().unwrap_or(name);
        out.push_str(&format!("    {name:<14}{bars}\n"));
    }
    out
}

pub(super) const PAST_RESULTS: &str = "Rule-based educational simulation. Past results do not predict \
     future ones. See DISCLAIMER.md.";

fn human(report: &BacktestOutput, run: &Run) -> String {
    let r = &report.result;
    let a = &report.assessment;
    let currency = r.initial_cash.currency;
    let money = |d| format!("{} {}", display_money(d, currency), run.currency());
    let (from, to) = run.period();
    let mut out = format!(
        "Backtest: {} on {} ({} bars)\n",
        r.strategy,
        short(&report.symbol),
        report.bars
    );
    out.push_str(&row("Period", &format!("{from} to {to}")));
    if let Some(file) = &run.args.query.file {
        out.push_str(&row("Symbols", &file.label()));
    }
    out.push_str(&row("Prices", &prices_text(report, run)));
    for missing in &report.missing_days {
        out.push_str(&row("Missing", &missing.text()));
    }
    for one in &report.instead {
        out.push_str(&row("Other source", &one.text()));
    }
    for bar in &report.unofficial_closes {
        out.push_str(&row("Last close", &unofficial_text(bar)));
    }
    out.push_str(&row("Initial Cash", &money(r.initial_cash.amount)));
    out.push_str(&row("Final Equity", &money(r.final_equity)));
    out.push_str(&row("Return", &format!("{:.2}%", r.total_return_pct)));
    out.push_str(&row("Max Drawdown", &format!("{:.2}%", r.max_drawdown_pct)));
    for (label, ratio) in [("Sharpe", r.sharpe), ("Sortino", r.sortino)] {
        if let Some(v) = ratio {
            out.push_str(&row(label, &format!("{v:.3}")));
        }
    }
    match &a.no_trades_reason {
        Some(why) => out.push_str(&row("Trades", &format!("none: {why}"))),
        None => out.push_str(&row(
            "Trades",
            &format!("{}; fees {}", trades_text(report), money(r.total_fees)),
        )),
    }
    if let Some(fees) = fees_by_model(r).filter(|_| a.no_trades_reason.is_none()) {
        out.push_str(&row("Fees", &fees));
    }
    if let Some(text) = calendar_text(r) {
        out.push_str(&row("Calendar", &text));
    }
    out.push_str(&row("Slippage", &slippage_text(report, run)));
    for (n, note) in volume_notes(report, run).iter().enumerate() {
        out.push_str(&row(if n == 0 { "Volume" } else { "" }, note));
    }
    if let Some(text) = short_text(report) {
        out.push_str(&row("Borrowing", &text));
    }
    if let Some(dividends) = &a.dividends {
        out.push_str(&row("Dividends", &dividends.note));
    }
    for warning in a
        .warnings
        .iter()
        .filter(|w| Some(*w) != a.no_trades_reason.as_ref())
    {
        out.push_str(&row("Warning", warning));
    }
    out.push_str(&row(
        "Invested",
        &format!(
            "{:.0}% of the time, {:.1}% of the account on average",
            a.exposure.time_in_market_pct, a.exposure.avg_cash_used_pct
        ),
    ));
    if r.rejected_orders > 0 {
        out.push_str(&row("Refused", &format!("{} order(s)", r.rejected_orders)));
        for refused in a.refused.iter().take(3) {
            let hint = refused.setting.map(setting_hint).unwrap_or_default();
            out.push_str(&row(
                "",
                &format!("{} because {}. {hint}", refused.count, refused.reason),
            ));
        }
    }
    if let Some(limit) = &report.loss_limit {
        out.push_str(&row("Loss limit", &loss_limit_text(limit)));
    }
    if !r.open_orders.is_empty() {
        out.push_str(&row(
            "Waiting",
            &format!("{} not filled when the data ended", r.open_orders.len()),
        ));
    }

    let lines = lines(report);
    out.push_str(&format!(
        "\n  {:<28}{:>11}{:>15}{:>20}\n",
        "", "RETURN", "MAX DRAWDOWN", "FINAL VALUE"
    ));
    for l in &lines {
        out.push_str(&format!(
            "  {:<28}{:>10.2}%{:>14.2}%{:>20}\n",
            l.name,
            l.return_pct,
            l.drawdown_pct,
            display_money(l.value, currency)
        ));
    }
    out.push_str(&format!("  {}\n", a.verdict.replace(", ", ",\n  ")));
    if let Some(confidence) = a.timing_confidence {
        out.push_str(&row("Timing", &timing_sentence(confidence)));
    }
    if let Some(note) = not_bought_note(report) {
        out.push_str(&format!("  {note}\n"));
    }
    if let Some(note) = &a.index_note {
        out.push_str(&row("No index", note));
    }
    out.push_str(&sparklines(&lines));
    if let Some(text) = report.tested_before.as_ref().and_then(tested_text) {
        out.push_str(&row("Tested before", &format!("{text} {LIST_TESTS}")));
    }
    out.push_str(&validation(report));
    out.push_str(&row("Note", PAST_RESULTS));
    out
}

/// Where the reader finds the earlier tests.
pub(super) const LIST_TESTS: &str = "`stockwise tested` lists yours.";

/// What the tests before this one mean for it. `None` when there were none.
pub(super) fn tested_text(before: &TestedBefore) -> Option<String> {
    let settings = match before.settings {
        0 => return None,
        1 => "1 other setting".to_string(),
        n => format!("{n} other settings"),
    };
    let sure = before.deflated_sharpe.map_or(String::new(), |v| {
        format!(
            " Counting all {} tries, the deflated Sharpe is {v:.2}: the chance that this is better than \
             the luckiest of them without skill. Below 0.95 is no proof.",
            before.tries
        )
    });
    Some(format!(
        "{settings} on the same symbols and an overlapping period.{sure} {}",
        before.note
    ))
}

/// The overfitting checks that were asked for.
fn validation(report: &BacktestOutput) -> String {
    let mut out = String::new();
    if let Some(w) = &report.walk_forward {
        out.push_str(&format!(
            "  Walk-Forward : {} folds | IS avg {:.2}% | OOS avg {:.2}%\n",
            w.folds.len(),
            w.avg_is_return_pct,
            w.avg_oos_return_pct
        ));
    }
    if let Some(m) = &report.monte_carlo {
        out.push_str(&format!(
            "  Monte Carlo  : {} runs | p5 {:.2}% | p50 {:.2}% | p95 {:.2}%\n",
            m.iterations, m.return_p5_pct, m.return_p50_pct, m.return_p95_pct
        ));
    }
    if let Some(c) = &report.cpcv {
        out.push_str(&cpcv_text(c));
    }
    out
}

pub(super) fn cpcv_text(c: &CpcvReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "  CPCV         : {} parameter sets | {} splits over {} periods (purge {}, embargo {})\n",
        c.trials.len(),
        c.pbo.n_splits,
        c.periods,
        c.purge,
        c.embargo
    ));
    out.push_str(&format!(
            "    Overfitting (PBO)   : in {:.0}% of splits the best in-sample settings ranked at or below the median out of sample\n",
            c.pbo.pbo * 100.0
        ));
    out.push_str(
            "                          (random prices score below 50% almost half of the time, so a low figure alone proves nothing)\n",
        );
    out.push_str(&format!(
        "    Out-of-sample Sharpe: {:.2} (median across splits)\n",
        c.pbo.median_oos_sharpe
    ));
    out.push_str(&format!(
            "    Best settings       : {}{}\n",
            c.best_params,
            c.best_dsr
                .map(|v| {
                    format!(
                        " (deflated Sharpe {v:.2}: the chance that it is better than the luckiest of {} tries without skill)",
                        c.trials.len()
                    )
                })
                .unwrap_or_default()
        ));
    out.push_str(&format!(
        "    {:<38} {:>9} {:>8} {:>6}\n",
        "SETTINGS", "RETURN", "SHARPE*", "FILLS"
    ));
    for t in &c.trials {
        out.push_str(&format!(
            "    {:<38} {:>8.2}% {:>8.2} {:>6}\n",
            t.params, t.total_return_pct, t.sharpe, t.fills
        ));
    }
    if let Some(note) = &c.note {
        out.push_str(&format!("    Note: {note}\n"));
    }
    out.push_str(
            "    * Leaves out days on which some settings were still getting ready, so it can differ from the Sharpe above\n",
        );
    out
}

#[cfg(test)]
#[path = "report_tests.rs"]
mod tests;
