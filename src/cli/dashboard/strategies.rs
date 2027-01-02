//! The paper strategies. What is on the disk is read at once. What needs prices is worked out behind the page, by
//! `report` (next to an index) and by `compare` (next to its backtest), so that the page has their numbers.

use crate::cli::config::WorkspaceConfig;
use crate::cli::monthly::{self, Measured, Part};
use crate::cli::paper_trades::{self, Row};
use crate::cli::pause::Pauses;
use crate::cli::run_compare::{self, Comparison};
use crate::cli::run_log::{self, Past};
use crate::cli::run_status;
use anyhow::Result;
use chrono::{DateTime, NaiveDate};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use stockwise_engine::StrategyKind;
use stockwise_types::InstrumentId;
use stockwise_venues::MarketFeed;
use stockwise_venues::history::session_date;

/// The number in an address. Nothing else gets further than this.
pub(super) fn parse(query: &str) -> Option<usize> {
    let number = query.strip_prefix("n=")?;
    let digits = (1..=4).contains(&number.len()) && number.bytes().all(|b| b.is_ascii_digit());
    digits.then(|| number.parse().ok())?
}

/// What the newest start of `run` was.
#[derive(Debug, Clone)]
pub(super) struct Start {
    pub symbols: Vec<String>,
    pub resolution: String,
    /// It was `run --once`.
    pub once: bool,
    pub on_now: bool,
    /// The last day, in UTC, on which it is known to have been on.
    pub last_on: NaiveDate,
    /// The newest bar it decided on.
    pub decided: Option<String>,
    pub basket: bool,
    /// A basket that chooses from a long list, `screen = true`.
    pub screen: bool,
}

/// One strategy as it is on the disk.
#[derive(Debug, Clone)]
pub(super) struct Kept {
    /// What addresses call it, from 1. The server gives it.
    pub number: usize,
    pub name: String,
    /// `None` for trades from before `run` saved its settings.
    pub start: Option<Start>,
    pub starts: usize,
    pub paused_since: Option<NaiveDate>,
    /// As in `order trades`, the newest first.
    pub trades: Vec<Row>,
}

/// Every strategy of the paper account, by name.
#[derive(Debug, Clone, Default)]
pub(super) struct Desk {
    pub strategies: Vec<Kept>,
}

fn day(ns: i64) -> NaiveDate {
    DateTime::from_timestamp_nanos(ns).date_naive()
}

fn start(past: &Past, now_ns: i64) -> Start {
    let settings = &past.settings;
    let decided = past.bars.iter().filter(|b| b.traded);
    let decided = decided.max_by_key(|b| b.close_ns).and_then(|bar| {
        let id: InstrumentId = bar.symbol.parse().ok()?;
        Some(session_date(&id, bar.open_ns))
    });
    let spec = settings.spec().ok();
    Start {
        symbols: settings.symbols.clone(),
        resolution: settings.resolution.clone(),
        once: settings.once,
        on_now: run_status::is_on(past, now_ns),
        last_on: day(past.stopped_ns.unwrap_or(past.last_ns)),
        decided,
        basket: spec
            .as_ref()
            .is_some_and(|spec| spec.kind == StrategyKind::Rebalance),
        screen: spec.is_some_and(|spec| spec.is_screen()),
    }
}

/// Read the paper account at `account` and what `run` keeps beside it. Nothing is changed.
pub(super) fn desk(account: &Path, now_ns: i64) -> Result<Desk> {
    let starts = run_log::read_all(&run_log::dir_beside(account))?;
    let names = monthly::paper_names(account)?;
    let trades = paper_trades::all(account)?;
    let traded = trades.iter().flat_map(|row| row.strategies());
    let all: BTreeSet<String> = names
        .iter()
        .cloned()
        .chain(traded.map(String::from))
        .collect();
    let pauses = Pauses::beside(account);
    let strategies = all.into_iter().map(|name| {
        // Those of an account that was removed are not in `names`.
        let own = || {
            let known = names.contains(&name);
            let name = name.as_str();
            let of = move |past: &&Past| known && past.settings.name.trim() == name;
            starts.iter().filter(of)
        };
        let paused = pauses.of(&name).unwrap_or_default();
        let paused = paused.last().filter(|pause| pause.to_ns.is_none());
        let mut trades: Vec<Row> = trades
            .iter()
            .filter(|row| row.strategies().any(|by| by == name))
            .cloned()
            .collect();
        trades.reverse();
        Kept {
            number: 0,
            start: own()
                .max_by_key(|past| past.settings.started_ns)
                .map(|past| start(past, now_ns)),
            starts: own().count(),
            paused_since: paused.map(|pause| day(pause.from_ns)),
            trades,
            name,
        }
    });
    Ok(Desk {
        strategies: strategies.collect(),
    })
}

impl Desk {
    /// Changes with every start and every trade, so that the numbers are worked out again after one.
    pub(super) fn state(&self) -> String {
        let each = self.strategies.iter().map(|kept| {
            let decided = kept.start.as_ref().and_then(|s| s.decided.clone());
            let trades = kept.trades.iter().map(Row::state).collect::<String>();
            format!("{}|{}|{decided:?}|{trades}", kept.name, kept.starts)
        });
        each.collect::<Vec<_>>().join("\n")
    }
}

/// A comparison with the backtest and what there is to say about its prices, or why there is none.
pub(super) type Drift = std::result::Result<(Comparison, Vec<String>), String>;

/// What needed prices.
#[derive(Debug)]
pub(super) struct Studied {
    /// As in `report` for the month that is not over, one for each strategy and currency.
    pub parts: Vec<Part>,
    /// As in `compare`, by the name of the strategy.
    pub drifts: BTreeMap<String, Drift>,
}

impl Studied {
    pub(super) fn of<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Part> {
        self.parts.iter().filter(move |part| part.is_of(name))
    }
}

/// Work out all strategies in `account`. Prices that are not in `vault` are asked for and not saved.
pub(super) async fn study(
    feed: &dyn MarketFeed,
    cfg: &WorkspaceConfig,
    account: &Path,
    vault: &Path,
    now_ns: i64,
) -> Result<Studied> {
    let (parts, _) = monthly::strategies(feed, account, now_ns).await?;
    let mut drifts = BTreeMap::new();
    for name in monthly::paper_names(account)? {
        let drift = run_compare::look(cfg, &name, account, vault, feed).await;
        drifts.insert(name, drift.map_err(|why| format!("{why:#}")));
    }
    Ok(Studied { parts, drifts })
}

/// What a strategy and its index made since its first day, in percent of its own money: `growth_pct` and
/// `index_growth_pct` of the last day in `report --json --daily`.
pub(super) fn made(measured: &Measured) -> (Option<f64>, Option<f64>) {
    if measured.returns.is_unknown() {
        return (None, None);
    }
    let last = measured.days.last();
    let pct = |growth: f64| (growth - 1.0) * 100.0;
    (
        last.map(|day| pct(day.growth)),
        last.filter(|_| measured.returns.index.is_some())
            .and_then(|day| day.index_growth.map(pct)),
    )
}

#[cfg(test)]
#[path = "strategies_tests.rs"]
pub(crate) mod tests;
