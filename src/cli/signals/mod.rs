//! `stockwise signal`: what the rule the user chose says about each share today, and how good it has
//! been on it.

mod output;
mod prices;

use crate::cli::config::WorkspaceConfig;
use crate::cli::error::bail_invalid;
use crate::cli::exchange_time::{hours_known, time_zone};
use crate::cli::history::{DAY_NS, date_range, now_ns};
use crate::cli::{OutputFormat, paper, report, symbols};
use anyhow::{Context, Result, bail};
use chrono::DateTime;
use clap::{ArgGroup, Subcommand};
use prices::{Prices, is_weekend, load};
use std::path::{Path, PathBuf};
use std::slice::from_ref;
use stockwise_engine::benchmark::market_index;
use stockwise_engine::{
    Answer, DEFAULT_ORDER_QTY, PriceList, ShareSignal, StrategyKind, TomlStrategySpec,
    resolve_strategy_spec, test_share,
};
use stockwise_types::{Bar, InstrumentId, Qty};
use stockwise_vault::Vault;
use stockwise_venues::{KeylessRouter, MarketFeed};

/// How far back a rule is tested: 5 years.
const TESTED_DAYS: i64 = 1826;
const MAX_SHARES: usize = 100;

/// What your rule says about shares.
#[derive(Debug, Clone, Subcommand)]
pub enum SignalCommand {
    /// Show what your rule says about each share after its last finished day, and how good the rule
    /// has been on it.
    #[command(
        after_help = "Example: stockwise signal check sma-cross --symbols AAPL,INFY.NS",
        group(ArgGroup::new("shares").required(true).args(["symbols", "group", "file"]))
    )]
    Check {
        /// A built-in name such as `sma-cross`, or a `.toml` rule file.
        strategy: String,
        /// Shares to check, comma separated.
        #[arg(long, value_delimiter = ',')]
        symbols: Vec<String>,
        /// Check the shares of this group in `stockwise.toml`.
        #[arg(long, value_name = "NAME")]
        group: Option<String>,
        /// Check the shares in this text file, one on each line.
        #[arg(long, value_name = "LIST")]
        file: Option<PathBuf>,
        /// First day to test (`YYYY-MM-DD`). Default: 5 years ago.
        #[arg(long)]
        from: Option<String>,
    },
}

/// A check that can start.
struct Request {
    spec: TomlStrategySpec,
    ids: Vec<InstrumentId>,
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
    /// Whether the market has opened since the last finished day. `None` when its hours are not known.
    pub opened_since: Option<bool>,
}

impl Row {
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
    let began_ns = now_ns();
    let mut action = action.clone();
    let SignalCommand::Check { symbols, .. } = &mut action;
    // The settings and a list file would bring the same question every time.
    *symbols = symbols::settle(symbols, symbols::chooser(format)).await?;
    let Request { spec, ids, from_ns } = request(cfg, &action, began_ns)?;
    let vault = Vault::open(&paper::vault_dir())?;
    let router = KeylessRouter::new()?;
    let rows = check(
        &router,
        &vault,
        (&spec, cfg.charges),
        &ids,
        from_ns,
        began_ns,
        &now_ns,
    )
    .await;
    output::emit(&rows, &spec, from_ns, format)?;
    if rows.iter().all(|row| row.tested().is_err()) {
        bail!("no share has an answer");
    }
    Ok(())
}

/// Check everything that needs no prices, so that a mistake costs no download.
fn request(cfg: &WorkspaceConfig, action: &SignalCommand, now_ns: i64) -> Result<Request> {
    let SignalCommand::Check {
        strategy,
        symbols,
        group,
        file,
        from,
    } = action;
    let ids =
        InstrumentId::one_per_listing(shares(cfg, symbols, group.as_deref(), file.as_deref())?);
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
        from_ns,
    })
}

fn shares(
    cfg: &WorkspaceConfig,
    symbols: &[String],
    group: Option<&str>,
    file: Option<&Path>,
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
    let Some(path) = file else {
        return symbols.iter().map(|raw| symbols::parse(raw)).collect();
    };
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read `{}`", path.display()))?;
    let mut ids = Vec::new();
    // Some editors put a byte order mark at the start.
    let lines = text.trim_start_matches('\u{feff}').lines().map(str::trim);
    for (n, line) in lines.enumerate() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let n = n + 1;
        if line.contains(|c: char| c == ',' || c.is_whitespace()) {
            bail_invalid!("one symbol on each line; line {n} has `{line}`");
        }
        let id = symbols::parse(line);
        ids.push(id.with_context(|| format!("line {n} of `{}`", path.display()))?);
    }
    if ids.is_empty() {
        bail_invalid!("there are no symbols in `{}`", path.display());
    }
    Ok(ids)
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
        let (mut unofficial, mut opened) = (false, None);
        let signal = loaded.and_then(|share| {
            let index = market_index(from_ref(&share.id))
                .and_then(|symbol| indices.get(&(symbol, share.dividends.is_total_return())))
                .cloned()
                .unwrap_or_else(|| Err(report::NO_INDEX.into()));
            unofficial = share.unofficial.is_some();
            opened = share
                .bars
                .last()
                .and_then(|last| opened_since(&share.id, last, loaded_ns));
            test_share(
                spec,
                &share.id,
                share.bars,
                from_ns,
                share.dividends,
                index,
                charges,
            )
        });
        rows.push(Row {
            id,
            signal,
            unofficial,
            opened_since: opened,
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
