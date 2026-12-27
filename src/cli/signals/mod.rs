//! `stockwise signal`: what the rule the user chose says about each share today, and how good it has
//! been on it.

mod list;
mod log;
mod output;
mod past;
mod prices;
mod scored;

use crate::cli::config::WorkspaceConfig;
use crate::cli::error::bail_invalid;
use crate::cli::exchange_time::{hours_known, time_zone};
use crate::cli::history::{DAY_NS, date_range, now_ns};
use crate::cli::symbol_file::SymbolFile;
use crate::cli::{OutputFormat, paper, report, symbols};
use anyhow::{Context, Result, bail};
use chrono::DateTime;
use clap::{ArgGroup, Args, Subcommand};
use list::Wanted;
pub(super) use log::log_path;
use log::{IS_OTHER_PERIOD, NOT_ASKED, keep, leave_out};
use prices::{Prices, is_weekend, load};
use std::path::PathBuf;
use std::slice::from_ref;
use stockwise_engine::benchmark::market_index;
use stockwise_engine::{
    Answer, DEFAULT_ORDER_QTY, LogEntry, PriceList, Saved, ShareSignal, SignalLog, StrategyKind,
    TomlStrategySpec, resolve_strategy_spec, test_share,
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
    /// Whether the market has opened since the last finished day. `None` when its hours are not known.
    pub opened_since: Option<bool>,
    /// What became of the answer in the signal log, or why it was not saved. `None` without an answer.
    pub saved: Option<Result<Saved, &'static str>>,
}

impl Row {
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
pub(crate) async fn run(
    cfg: &WorkspaceConfig,
    action: &SignalCommand,
    format: OutputFormat,
) -> Result<()> {
    match action {
        SignalCommand::Check(args) => run_check(cfg, args, format).await,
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

async fn run_check(cfg: &WorkspaceConfig, args: &CheckArgs, format: OutputFormat) -> Result<()> {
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
    let mut rows = check(
        &router,
        &vault,
        (&spec, cfg.charges),
        &ids,
        from_ns,
        began_ns,
        &now_ns,
    )
    .await;
    if let Some(file) = &file {
        name_lines(&mut rows, file);
    }
    if args.no_log {
        leave_out(&mut rows, NOT_ASKED);
    } else if args.from.is_some() {
        leave_out(&mut rows, IS_OTHER_PERIOD);
    } else if let Some(warning) = keep(&mut rows, &spec, &log_path(), now_ns()) {
        eprintln!("warning: {warning}");
    }
    output::emit(&rows, &spec, from_ns, format)?;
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
        spec: rule(strategy)?,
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
        let Some(group) = cfg.groups.iter().find(|group| group.name == name) else {
            let names: Vec<&str> = cfg.groups.iter().map(|group| group.name.as_str()).collect();
            if names.is_empty() {
                bail_invalid!("there is no group `{name}`: your settings have no `[[groups]]`");
            }
            bail_invalid!(
                "there is no group `{name}` in your settings; there are: {}",
                names.join(", ")
            );
        };
        return Ok(group.watch.clone());
    }
    match file {
        Some(file) => Ok(file.ids()),
        None => symbols.iter().map(|raw| symbols::parse(raw)).collect(),
    }
}

/// The rule, sized as it is tested. Built once here, so that a bad file is one error and not a reason
/// on every share.
fn rule(strategy: &str) -> Result<TomlStrategySpec> {
    let failed = || format!("failed to load strategy `{strategy}`");
    let spec = resolve_strategy_spec(strategy, Qty::new(DEFAULT_ORDER_QTY)).with_context(failed)?;
    if spec.kind == StrategyKind::Rebalance {
        bail_invalid!(
            "a basket compares shares with each other, so it has no signal for one share; use \
             `stockwise backtest`"
        );
    }
    let spec = spec.with_size("100%").with_context(failed)?;
    spec.clone().build().with_context(failed)?;
    Ok(spec)
}

/// Test `spec` on each of `ids` from `from_ns` on, with the days that ended by `now_ns`. A long list
/// loads for minutes, so `clock` tells the time after that. The rows come in the order in which they
/// are shown.
pub(super) async fn check(
    feed: &dyn MarketFeed,
    vault: &Vault,
    (spec, charges): (&TomlStrategySpec, PriceList),
    ids: &[InstrumentId],
    from_ns: i64,
    now_ns: i64,
    clock: &(dyn Fn() -> i64 + Sync),
) -> Vec<Row> {
    let warmup = spec.warmup_bars();
    let Prices { shares, indices } = load(feed, vault, ids, warmup, from_ns, now_ns).await;
    let loaded_ns = clock();
    let mut rows = Vec::with_capacity(shares.len());
    for (id, loaded) in shares {
        let (mut unofficial, mut opened, mut instead) = (false, None, None);
        let signal = loaded.and_then(|share| {
            let index = market_index(from_ref(&share.id))
                .and_then(|symbol| indices.get(&(symbol, share.dividends.is_total_return())))
                .cloned()
                .unwrap_or_else(|| Err(report::NO_INDEX.into()));
            unofficial = share.unofficial.is_some();
            instead = share.instead;
            opened = share
                .bars
                .last()
                .and_then(|last| opened_since(&share.id, last, loaded_ns));
            test_share(
                spec,
                &share.id,
                share.bars,
                prices::start_of_day(&share.id, from_ns),
                share.dividends,
                index,
                charges,
            )
        });
        rows.push(Row {
            id,
            signal,
            unofficial,
            instead,
            opened_since: opened,
            saved: None,
        });
    }
    rows.sort_by_key(Row::place);
    rows
}

/// Whether the market of `id` has opened since its bar `last`, so that the next open is gone. `None`
/// when its hours are not known.
fn opened_since(id: &InstrumentId, last: &Bar, now_ns: i64) -> Option<bool> {
    if !hours_known(id) {
        return None;
    }
    let local = |ts_ns| {
        let utc = DateTime::from_timestamp_nanos(ts_ns);
        time_zone(id).local_at(utc).naive_local()
    };
    let (open, now) = (local(last.open_ts_ns), local(now_ns));
    let mut first = open.date() + chrono::Days::new(1);
    // `load` refuses a share that lacks a trading day of its index, so a weekday that is over and
    // has no bar was a holiday.
    if market_index(from_ref(id)).is_some() {
        first = first.max(now.date());
    }
    let next = first
        .iter_days()
        .find(|day| id.is_crypto_pair() || !is_weekend(*day))?;
    Some(next.and_time(open.time()) <= now)
}

#[cfg(test)]
mod tests;
