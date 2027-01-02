//! `stockwise signal`: what the rule the user chose says about each share today, and how good it has
//! been on it.

mod for_ai;
mod list;
mod log;
mod output;
pub(super) mod past;
pub(super) mod prices;
mod scored;
mod tell;

use crate::cli::alerts::Courier;
use crate::cli::config::WorkspaceConfig;
use crate::cli::error::bail_invalid;
use crate::cli::exchange_time::hours_known;
use crate::cli::history::{DAY_NS, date_range, now_ns};
use crate::cli::symbol_file::SymbolFile;
use crate::cli::{OutputFormat, paper, report, run, symbols};
use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Datelike};
use clap::{ArgGroup, Args, Subcommand};
pub(super) use for_ai::answer as answer_ai;
pub(in crate::cli) use list::Rules;
use list::Wanted;
pub(super) use log::log_path;
use log::{IS_OTHER_PERIOD, NOT_ASKED, keep, leave_out};
pub(super) use output::{csv_line, wrapped};
use prices::{Prices, load_references, load_with_days};
use std::path::PathBuf;
use std::slice::from_ref;
use stockwise_bus::holidays::{
    DayStatus, ExtraDays, closed_holiday, day_status, exchange_date, exchange_tz, is_trading_day,
    list_ended_notes, session_window_ns,
};
use stockwise_bus::hours::session_ns;
use stockwise_engine::benchmark::market_index;
use stockwise_engine::{
    Answer, DEFAULT_ORDER_QTY, EarningsCalendar, LogEntry, PriceList, Saved, ShareSignal,
    SignalLog, StrategyKind, TomlStrategySpec, resolve_strategy_spec, test_share,
};
use stockwise_types::{Bar, InstrumentId, Qty};
use stockwise_vault::Vault;
use stockwise_venues::{Backup, Instead, KeylessRouter, MarketFeed, route_venue};

/// How far back a rule is tested: 5 years.
const TESTED_DAYS: i64 = 1826;
const MAX_SHARES: usize = 100;

/// What your rule says about shares.
#[derive(Debug, Clone, Subcommand)]
pub enum SignalCommand {
    /// Show what your rule says about each share after its last finished day, and how good the rule
    /// has been on it. Every answer is saved in your signal log.
    #[command(after_help = "Example: stockwise signal check sma-cross --symbols AAPL,INFY.NS")]
    Check(CheckArgs),
    /// Show the saved signals, newest first. Nothing changes or deletes them.
    #[command(after_help = "Example: stockwise signal list --symbols INFY.NS --all")]
    List {
        /// Only these shares, comma separated.
        #[arg(long, value_delimiter = ',')]
        symbols: Vec<String>,
        /// Only this rule with the settings it has now: a built-in name or a `.toml` rule file.
        #[arg(long)]
        strategy: Option<String>,
        /// Also the checks that said HOLD or OUT, not only ENTER and EXIT.
        #[arg(long)]
        all: bool,
    },
    /// Show how the saved signals turned out after 20 trading days, against ordinary days of the same
    /// shares.
    #[command(after_help = "Example: stockwise signal score --strategy sma-cross")]
    Score {
        /// Only this rule with the settings it has now: a built-in name or a `.toml` rule file.
        #[arg(long)]
        strategy: Option<String>,
    },
}

/// What `signal check` is asked for.
#[derive(Debug, Clone, Args)]
#[command(group(ArgGroup::new("shares").required(true).args(["symbols", "group", "file"])))]
pub struct CheckArgs {
    /// A built-in name such as `sma-cross`, or a `.toml` rule file.
    strategy: String,
    /// Shares to check, comma separated.
    #[arg(long, value_delimiter = ',')]
    symbols: Vec<String>,
    /// Check the shares of this group in `stockwise.toml`.
    #[arg(long, value_name = "NAME")]
    group: Option<String>,
    /// Check the shares in this text file: one on each line, or several with commas.
    #[arg(long, value_name = "LIST")]
    file: Option<PathBuf>,
    /// First day to test (`YYYY-MM-DD`). Default: 5 years ago. Such a check is not saved.
    #[arg(long)]
    from: Option<String>,
    /// Do not save the answers in your signal log.
    #[arg(long)]
    no_log: bool,
    /// Send one message to the targets of `notify` when your rule changed to ENTER or EXIT since the last
    /// saved check, or has no answer. The same day is not told twice.
    #[arg(long, conflicts_with_all = ["no_log", "from"])]
    tell_changes: bool,
}

/// A check that can start.
struct Request {
    spec: TomlStrategySpec,
    ids: Vec<InstrumentId>,
    /// Where `ids` are from, with `--file`.
    file: Option<SymbolFile>,
    from_ns: i64,
}

/// One share of a check.
pub(super) struct Row {
    /// The share as the user named it.
    pub id: InstrumentId,
    /// `Err` is the reason why nothing could be tested.
    pub signal: Result<ShareSignal, String>,
    /// Whether the last close is Yahoo's last price, because the official one is not out yet.
    pub unofficial: bool,
    /// Set when the prices are from another source than usual.
    pub instead: Option<Instead>,
    /// Set when the prices of a symbol the rules look at are from another source than usual.
    pub ref_instead: Vec<Instead>,
    /// Whether the last close of such a symbol is not official yet.
    pub ref_unofficial: bool,
    /// Whether the market has opened since the last finished day. `None` when its hours are not known.
    pub opened_since: Option<bool>,
    /// Today's known exchange holiday name, if closed and no regular price exists for today.
    pub holiday: Option<String>,
    /// What became of the answer in the signal log, or why it was not saved. `None` without an answer.
    pub saved: Option<Result<Saved, &'static str>>,
}

impl Row {
    /// Whether every close that the answer is from is the official one.
    fn is_official(&self) -> bool {
        !self.unofficial && !self.ref_unofficial
    }

    /// The source of the prices, for machines.
    fn source(&self) -> &str {
        let other = self.instead.as_ref().map(|instead| instead.source.as_str());
        other.unwrap_or_else(|| route_venue(&self.id))
    }

    /// The test behind an answer, or the reason for NO ANSWER.
    fn tested(&self) -> Result<&ShareSignal, &str> {
        match &self.signal {
            Ok(ShareSignal {
                answer: Answer::NoAnswer(reason),
                ..
            })
            | Err(reason) => Err(reason),
            Ok(signal) => Ok(signal),
        }
    }

    /// Place in a list: what asks for a decision comes first. Never the record, which would turn luck
    /// into a ranking.
    fn place(&self) -> u8 {
        match self.tested().map(|signal| &signal.answer) {
            Ok(Answer::Enter) => 0,
            Ok(Answer::Exit) => 1,
            Ok(Answer::Hold) => 2,
            Ok(Answer::Out) => 3,
            Ok(Answer::NoAnswer(_)) | Err(_) => 4,
        }
    }
}

/// Execute `stockwise signal …`.
pub(crate) async fn execute(
    cfg: &WorkspaceConfig,
    action: &SignalCommand,
    webhook: Option<String>,
    format: OutputFormat,
) -> Result<()> {
    match action {
        SignalCommand::Check(args) => run_check(cfg, args, webhook, format).await,
        SignalCommand::List {
            symbols,
            strategy,
            all,
        } => {
            let choose = symbols::chooser(format);
            let wanted = wanted(symbols, strategy.as_deref(), *all, choose)?;
            list::emit(&saved()?, &wanted, format)
        }
        SignalCommand::Score { strategy } => {
            let wanted = wanted(&[], strategy.as_deref(), true, None)?;
            let saved = saved()?;
            let vault = Vault::open(&paper::vault_dir())?;
            let feed = KeylessRouter::new()?;
            let scores =
                scored::scores(&feed, &vault, &saved, &wanted, cfg.charges, now_ns()).await;
            if let Some(warning) = scored::not_updated_text(&scores.not_updated) {
                eprintln!("warning: {warning}");
            }
            scored::emit(&scores, &saved, &wanted, format)
        }
    }
}

/// The saved signals, newest first.
fn saved() -> Result<Vec<LogEntry>> {
    let path = log_path();
    let read = || match SignalLog::open_existing(&path)? {
        Some(log) => log.entries(),
        None => Ok(Vec::new()),
    };
    read().with_context(|| format!("failed to read the signal log at {}", path.display()))
}

/// Which saved signals to show.
fn wanted(
    symbols: &[String],
    strategy: Option<&str>,
    all: bool,
    choose: symbols::Choose<'_>,
) -> Result<Wanted> {
    let ids = symbols
        .iter()
        .map(|typed| Ok(symbols::settle_offline(typed, choose)?.0));
    Ok(Wanted {
        ids: ids.collect::<Result<_>>()?,
        settings_hash: strategy
            .map(|name| Ok::<_, anyhow::Error>(rule(name)?.signal_settings().1))
            .transpose()?,
        all,
    })
}

async fn run_check(
    cfg: &WorkspaceConfig,
    args: &CheckArgs,
    webhook: Option<String>,
    format: OutputFormat,
) -> Result<()> {
    if !args.tell_changes {
        let (rows, spec, from_ns) = checked(cfg, args, format).await?.0;
        return shown(&rows, &spec, from_ns, format);
    }
    let targets = tell::targets(&cfg.notify)?;
    // The computer may have started this, and then nobody reads what it prints.
    let told = |e: &anyhow::Error| run::tell_failure("signal check", &args.strategy, e);
    let ((rows, spec, from_ns), warning) =
        checked(cfg, args, format).await.inspect_err(|e| told(e))?;
    // Before the answers are printed: whoever reads those may stop reading.
    let courier = Courier::new(webhook);
    let sent = match warning {
        Some(warning) => Err(anyhow!(warning)),
        None => tell::tell(&log_path(), &rows, &spec, (&targets, &courier), &now_ns).await,
    };
    let printed = shown(&rows, &spec, from_ns, format);
    let sent = sent.inspect_err(|e| told(e))?;
    for note in &sent.notes {
        eprintln!("note: {note}");
    }
    if !sent.failed.is_empty() {
        bail!(tell::not_sent(&sent.failed));
    }
    printed
}

/// The rows of a check, its rule and the first day of the test.
type Checked = (Vec<Row>, TomlStrategySpec, i64);

/// Load the prices, test the rule and save the answers. Also returns why they could not be saved.
async fn checked(
    cfg: &WorkspaceConfig,
    args: &CheckArgs,
    format: OutputFormat,
) -> Result<(Checked, Option<String>)> {
    let began_ns = now_ns();
    let mut args = args.clone();
    // The settings and a list file would bring the same question every time.
    args.symbols = symbols::settle(&args.symbols, symbols::chooser(format)).await?;
    let Request {
        spec,
        ids,
        file,
        from_ns,
    } = request(cfg, &args, began_ns)?;
    let vault = Vault::open(&paper::vault_dir())?;
    let router = KeylessRouter::new()?.with_backup(Backup::new(vault.root()));
    let mut rows = check_with_holidays(
        &router,
        &vault,
        (&spec, cfg.charges),
        &cfg.holidays,
        &ids,
        from_ns,
        began_ns,
        &now_ns,
    )
    .await;
    for note in list_ended_notes(&ids, began_ns) {
        eprintln!("note: {note}");
    }
    if let Some(file) = &file {
        name_lines(&mut rows, file);
    }
    let mut warning = None;
    if args.no_log {
        leave_out(&mut rows, NOT_ASKED);
    } else if args.from.is_some() {
        leave_out(&mut rows, IS_OTHER_PERIOD);
    } else {
        warning = keep(&mut rows, &spec, &log_path(), now_ns());
    }
    if let Some(warning) = &warning {
        eprintln!("warning: {warning}");
    }
    Ok(((rows, spec, from_ns), warning))
}

fn shown(rows: &[Row], spec: &TomlStrategySpec, from_ns: i64, format: OutputFormat) -> Result<()> {
    output::emit(rows, spec, from_ns, format)?;
    if rows.iter().all(|row| row.tested().is_err()) {
        bail!("no share has an answer");
    }
    Ok(())
}

/// Check everything that needs no prices, so that a mistake costs no download.
fn request(cfg: &WorkspaceConfig, args: &CheckArgs, now_ns: i64) -> Result<Request> {
    let CheckArgs {
        strategy,
        symbols,
        group,
        file,
        from,
        no_log: _,
        tell_changes: _,
    } = args;
    let file = SymbolFile::given(file.as_deref())?;
    let ids = InstrumentId::one_per_listing(shares(cfg, symbols, group.as_deref(), file.as_ref())?);
    if ids.is_empty() {
        bail_invalid!("there are no shares to check");
    }
    if ids.len() > MAX_SHARES {
        bail_invalid!(
            "at most {MAX_SHARES} shares in one check; got {}",
            ids.len()
        );
    }
    // From midnight, so that every check of a day tests the same period.
    let from_ns = date_range(from.as_deref(), None)?
        .0
        .unwrap_or((now_ns.div_euclid(DAY_NS) - TESTED_DAYS) * DAY_NS);
    if from_ns > now_ns {
        bail_invalid!("`--from` is in the future");
    }
    Ok(Request {
        // It is not used, and the answer says so also when it is from the settings.
        spec: rule(strategy)?.with_max_drawdown(cfg.max_drawdown_pct)?,
        ids,
        file,
        from_ns,
    })
}

/// Say where a symbol stands that could not be tested.
fn name_lines(rows: &mut [Row], file: &SymbolFile) {
    for row in rows {
        if let Err(reason) = &mut row.signal
            && let Some(line) = file.line_in(&row.id.to_string())
        {
            *reason = format!("{line}: {reason}");
        }
    }
}

fn shares(
    cfg: &WorkspaceConfig,
    symbols: &[String],
    group: Option<&str>,
    file: Option<&SymbolFile>,
) -> Result<Vec<InstrumentId>> {
    if let Some(name) = group {
        return self::group(cfg, name);
    }
    match file {
        Some(file) => Ok(file.ids()),
        None => symbols.iter().map(|raw| symbols::parse(raw)).collect(),
    }
}

/// The symbols of the group `name` in the settings.
pub(super) fn group(cfg: &WorkspaceConfig, name: &str) -> Result<Vec<InstrumentId>> {
    if let Some(group) = cfg.groups.iter().find(|group| group.name == name) {
        return Ok(group.watch.clone());
    }
    let names: Vec<&str> = cfg.groups.iter().map(|group| group.name.as_str()).collect();
    if names.is_empty() {
        bail_invalid!("there is no group `{name}`: your settings have no `[[groups]]`");
    }
    bail_invalid!(
        "there is no group `{name}` in your settings; there are: {}",
        names.join(", ")
    );
}

/// The rule, sized as it is tested. Built once here, so that a bad file is one error and not a reason
/// on every share.
fn rule(strategy: &str) -> Result<TomlStrategySpec> {
    let failed = || format!("failed to load strategy `{strategy}`");
    let spec = resolve_strategy_spec(strategy, Qty::new(DEFAULT_ORDER_QTY)).with_context(failed)?;
    if spec.kind == StrategyKind::Rebalance {
        bail_invalid!(
            "a basket compares shares with each other, so it has no signal for one share; use \
             `stockwise screen check` to see what it would choose, or `stockwise backtest`"
        );
    }
    let spec = spec.with_size("100%").with_context(failed)?;
    let (cal, cal_warnings) = EarningsCalendar::load_default_checked();
    for warning in cal_warnings {
        eprintln!("warning: {warning}");
    }
    let spec = spec.with_earnings(std::sync::Arc::new(cal));
    spec.check_symbols()
        .and_then(|()| spec.reference_symbols())
        .and_then(|_| spec.clone().with_references(Vec::new()).build())
        .with_context(failed)?;
    Ok(spec)
}

/// Test `spec` on each of `ids` from `from_ns` on, with the days that ended by `now_ns`, accounting
/// for user-added `[[holidays]]` entries. A long list loads for minutes, so `clock` tells the time
/// after that. The rows come in the order in which they are shown.
#[expect(clippy::too_many_arguments)]
pub(super) async fn check_with_holidays(
    feed: &dyn MarketFeed,
    vault: &Vault,
    (spec, charges): (&TomlStrategySpec, PriceList),
    extra: &ExtraDays,
    ids: &[InstrumentId],
    from_ns: i64,
    now_ns: i64,
    clock: &(dyn Fn() -> i64 + Sync),
) -> Vec<Row> {
    let warmup = spec.warmup_bars();
    let (Prices { shares, indices }, last_days) =
        load_with_days(feed, vault, ids, warmup, from_ns, now_ns).await;
    // `test_share` drops `max_positions` and its `rank_by`, so symbols used only there are not loaded.
    let mut alone = spec.clone();
    alone.leave_out_max_positions();
    let references = load_references(
        feed, vault, &alone, &shares, from_ns, now_ns, &last_days, extra,
    );
    let references = references.await;
    let bars = references.as_ref().map_or(&[][..], |refs| &refs.bars);
    let spec_with_refs = spec.clone().with_references(bars.to_vec());
    let loaded_ns = clock();
    let mut rows = Vec::with_capacity(shares.len());
    for (id, loaded) in shares {
        let (mut unofficial, mut opened, mut instead, mut holiday) = (false, None, None, None);
        let (mut ref_instead, mut ref_unofficial) = (Vec::new(), false);
        let signal = loaded.and_then(|share| {
            let refs = references.as_ref().map_err(Clone::clone)?;
            let about = refs.about(&share, extra);
            let index = market_index(from_ref(&share.id))
                .and_then(|symbol| indices.get(&(symbol, share.dividends.is_total_return())))
                .cloned()
                .unwrap_or_else(|| Err(report::NO_INDEX.into()));
            unofficial = share.unofficial.is_some();
            instead = share.instead;
            opened = share.bars.last().and_then(|last| {
                opened_since_with(&share.id, last, loaded_ns, extra, share.today_open_ns)
            });
            let today = exchange_date(&share.id, loaded_ns);
            let has_today_bar = share
                .today_open_ns
                .is_some_and(|open_ts_ns| exchange_date(&share.id, open_ts_ns) == today)
                || share
                    .bars
                    .last()
                    .is_some_and(|last| exchange_date(&share.id, last.open_ts_ns) == today);
            if !has_today_bar {
                holiday = closed_holiday(&share.id, today, extra);
            }
            let mut signal = test_share(
                &spec_with_refs,
                &share.id,
                share.bars,
                prices::start_of_day(&share.id, from_ns),
                share.dividends,
                index,
                charges,
            )?;
            signal
                .assessment
                .warnings
                .extend(refs.warnings.iter().cloned().chain(about.warnings));
            (ref_instead, ref_unofficial) = (refs.instead.clone(), about.unofficial);
            Ok(signal)
        });
        rows.push(Row {
            id,
            signal,
            unofficial,
            instead,
            ref_instead,
            ref_unofficial,
            opened_since: opened,
            holiday,
            saved: None,
        });
    }
    rows.sort_by_key(Row::place);
    rows
}

/// Whether the market of `id` has opened since its bar `last`, so that the next open is gone. `None`
/// when its hours are not known.
#[cfg(test)]
fn opened_since(id: &InstrumentId, last: &Bar, now_ns: i64) -> Option<bool> {
    opened_since_with(id, last, now_ns, &ExtraDays::default(), None)
}

fn opened_since_with(
    id: &InstrumentId,
    last: &Bar,
    now_ns: i64,
    extra: &ExtraDays,
    today_open_ns: Option<i64>,
) -> Option<bool> {
    if !hours_known(id) {
        return None;
    }
    let tz = exchange_tz(id);
    let local = |ts_ns| {
        let utc = DateTime::from_timestamp_nanos(ts_ns);
        tz.local_at(utc).naive_local()
    };
    let (open, now) = (local(last.open_ts_ns), local(now_ns));
    // A regular price from the source after `last`'s day proves the market opened, even if the
    // day is on the holiday list.
    if let Some(today_open) = today_open_ns
        && today_open <= now_ns
        && exchange_date(id, today_open) > open.date()
    {
        return Some(true);
    }
    let mut first = open.date() + chrono::Days::new(1);
    // `load` refuses a share that lacks a trading day of its index, so a weekday that is over and
    // has no bar was a holiday.
    if market_index(from_ref(id)).is_some() {
        first = first.max(now.date());
    }
    let next = first
        .iter_days()
        .find(|day| is_trading_day(id, *day, extra))?;
    if matches!(
        day_status(id, next, extra),
        DayStatus::SpecialSession { .. }
    ) {
        let window = session_window_ns(id, next, extra)?;
        return Some(window.start <= now_ns);
    }
    if matches!(
        day_status(id, open.date(), extra),
        DayStatus::SpecialSession { .. }
    ) && let Some(window) = session_ns(id, i64::from(next.num_days_from_ce() - 719_163))
    {
        return Some(window.start <= now_ns);
    }
    Some(next.and_time(open.time()) <= now)
}

#[cfg(test)]
mod tests;
