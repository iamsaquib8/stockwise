//! `stockwise pause` and `stockwise resume`: a paper strategy that is paused buys nothing and still sells.
//!
//! The pauses are in the file `paused.json` beside the paper account. `run` reads it before each price and
//! each order, so that it needs no message from here. The ones that are over stay in it, for `compare` and
//! `report`.

use crate::cli::error::bail_invalid;
use crate::cli::run_days::{change_file, read_file};
use crate::cli::run_log::{self, Past};
use crate::cli::{OutputFormat, paper};
use anyhow::{Context, Result};
use chrono::{DateTime, SecondsFormat};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use stockwise_engine::{
    DEFAULT_ORDER_QTY, OpenOrder, PaperBackplane, PortfolioLedger, StrategyKind,
    resolve_strategy_spec,
};
use stockwise_types::{Qty, Side};
use stockwise_venues::history::now_ns;
use stockwise_venues::waiting;

/// Why a purchase was refused, and what `compare` recognizes it by.
pub(super) const PAUSED: &str = "the strategy is paused";

/// The number in the file. A higher one is not read.
const FORMAT: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Pause {
    pub(super) from_ns: i64,
    /// `None` while it lasts.
    #[serde(default)]
    pub(super) to_ns: Option<i64>,
}

impl Pause {
    /// Whether the strategy was paused at some moment from `from_ns` to `to_ns`.
    pub(super) fn meets(&self, from_ns: i64, to_ns: i64) -> bool {
        self.from_ns <= to_ns && self.to_ns.is_none_or(|end| end > from_ns)
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Saved {
    format: u32,
    /// By the name of the strategy, the oldest pause first.
    strategies: BTreeMap<String, Vec<Pause>>,
}

impl Default for Saved {
    fn default() -> Self {
        Self {
            format: FORMAT,
            strategies: BTreeMap::new(),
        }
    }
}

impl Saved {
    /// The pause that `strategy` is in.
    fn now(&self, strategy: &str) -> Option<&Pause> {
        let last = self.strategies.get(strategy.trim())?.last()?;
        last.to_ns.is_none().then_some(last)
    }
}

/// The file with the pauses.
#[derive(Debug, Clone)]
pub(super) struct Pauses(PathBuf);

impl Pauses {
    /// Those of the paper account `account`.
    pub(super) fn beside(account: &Path) -> Self {
        Self(account.with_file_name("paused.json"))
    }

    pub(super) fn path(&self) -> &Path {
        &self.0
    }

    fn read(&self) -> Result<Saved> {
        let saved: Saved = read_file(&self.0, "which strategies are paused")?;
        Self::known(&saved)?;
        Ok(saved)
    }

    fn known(saved: &Saved) -> Result<()> {
        if saved.format > FORMAT {
            bail_invalid!(
                "the list of paused strategies has format {}, but this version reads up to {FORMAT}; update stockwise",
                saved.format
            );
        }
        Ok(())
    }

    /// Every pause of `strategy`.
    pub(super) fn of(&self, strategy: &str) -> Result<Vec<Pause>> {
        let mut saved = self.read()?;
        let own = saved.strategies.remove(strategy.trim());
        Ok(own.unwrap_or_default())
    }

    /// Why `strategy` may not buy now, and when its newest pause began, also one that is over. When the file cannot be
    /// read, nobody knows whether it may, so it may not.
    pub(super) fn look(&self, strategy: &str) -> (Option<String>, Option<i64>) {
        match self.read() {
            Ok(saved) => {
                let own = saved.strategies.get(strategy.trim());
                let last = own.and_then(|own| own.last());
                (
                    saved.now(strategy).map(|_| PAUSED.to_string()),
                    last.map(|pause| pause.from_ns),
                )
            }
            Err(why) => (Some(format!("{why:#}")), None),
        }
    }

    /// Pause `strategy` from now on. Returns since when it is, and whether it was before.
    pub(super) fn pause(&self, strategy: &str, now_ns: i64) -> Result<(i64, bool)> {
        self.change(|saved| {
            if let Some(pause) = saved.now(strategy) {
                return (pause.from_ns, true);
            }
            let own = saved.strategies.entry(strategy.trim().into()).or_default();
            own.push(Pause {
                from_ns: now_ns,
                to_ns: None,
            });
            (now_ns, false)
        })
    }

    /// Let `strategy` go on. Returns whether it was paused.
    pub(super) fn resume(&self, strategy: &str, now_ns: i64) -> Result<bool> {
        self.change(|saved| {
            let own = saved.strategies.get_mut(strategy.trim());
            let last = own.and_then(|own| own.last_mut());
            let Some(last) = last.filter(|last| last.to_ns.is_none()) else {
                return false;
            };
            // A clock that was set back must not make a pause end before it began.
            last.to_ns = Some(now_ns.max(last.from_ns));
            true
        })
    }

    fn change<T>(&self, change: impl FnOnce(&mut Saved) -> T) -> Result<T> {
        change_file(&self.0, "which strategies are paused", |saved| {
            Self::known(saved)?;
            Ok(change(saved))
        })
    }
}

/// Whether `run` stored `id` for an order of this strategy: `<name>-<number>`, or `<name>-stop-<number>`.
pub(super) fn is_order_of(strategy: &str, id: &str) -> bool {
    let own = waiting::strategy_order_id(id).and_then(|id| id.strip_prefix(strategy));
    let number = own.and_then(|rest| rest.strip_prefix('-'));
    let number = number.map(|rest| rest.strip_prefix("stop-").unwrap_or(rest));
    number.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The orders among `open` that a pause of `strategy` ends: its purchases, but not one that closes a short
/// position.
pub(super) fn waiting_buys(
    strategy: &str,
    open: Vec<OpenOrder>,
    ledger: &PortfolioLedger,
) -> Vec<OpenOrder> {
    let is_short = |order: &OpenOrder| {
        let held = ledger.position(&order.instrument);
        held.is_some_and(|held| held.net_qty().is_sign_negative() && !held.net_qty().is_zero())
    };
    let ends = |order: &OpenOrder| {
        order.side == Side::Buy && is_order_of(strategy, &order.client_order_id) && !is_short(order)
    };
    open.into_iter().filter(ends).collect()
}

/// What a pause means, for the person who asked for it and for the one who reads the output of `run`.
pub(super) fn meaning(basket: bool) -> &'static str {
    if basket {
        "It does not rebalance, so its shares stay as they are and none is sold, also one that its rules would \
         drop. A sale that already waits still fills. `stockwise order sell` sells a share"
    } else {
        "It buys nothing. Sales, stops and other exits go on"
    }
}

/// Execute `stockwise pause` or, with `go_on`, `stockwise resume`.
pub(super) fn run(
    typed: &str,
    go_on: bool,
    kill_switch_armed: bool,
    format: OutputFormat,
) -> Result<()> {
    if format == OutputFormat::Csv {
        bail_invalid!("`pause` and `resume` have no `--csv`; use `--json`");
    }
    let account = paper::db_path();
    let past = run_log::read_all(&run_log::dir_beside(&account))?;
    let (name, basket) = named(typed, &past)?;
    let pauses = Pauses::beside(&account);
    if go_on {
        let was_paused = pauses.resume(&name, now_ns())?;
        return told_resume(&name, was_paused, basket, kill_switch_armed, format);
    }
    let open = |paper: &PaperBackplane| -> Result<Vec<OpenOrder>> {
        Ok(waiting_buys(&name, paper.open_orders()?, paper.ledger()))
    };
    // Without an account nothing can wait, and looking must not make one.
    let mut paper = match account.exists() {
        true => Some(PaperBackplane::open(&account)?),
        false => None,
    };
    let waiting = paper.as_ref().map_or(Ok(Vec::new()), open)?;
    if format == OutputFormat::Human && !waiting.is_empty() {
        println!("The waiting purchases of `{name}` are cancelled now:");
        for order in &waiting {
            println!("  {}", order_text(order));
        }
    }
    // First the pause, then the orders: a `run` that is on must not place another one in between.
    let (since_ns, was_paused) = pauses.pause(&name, now_ns())?;
    let mut cancelled = Vec::new();
    if let Some(paper) = &mut paper {
        // Again: some can have filled or come since.
        for order in open(paper)? {
            let ended = paper
                .cancel_order(&order.client_order_id)
                .with_context(|| {
                    format!("`{name}` is paused, but {} still waits", order_text(&order))
                })?;
            if matches!(ended, stockwise_types::ExecutionEvent::Cancelled { .. }) {
                cancelled.push(order);
            }
        }
    }
    if format == OutputFormat::Json {
        let orders = cancelled.iter().map(|order| {
            json!({
                "client_order_id": order.client_order_id,
                "symbol": order.instrument,
                "qty": order.qty,
            })
        });
        let answer = json!({
            "strategy": name,
            "paused": true,
            "since": rfc3339(since_ns),
            "cancelled_orders": orders.collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&answer)?);
        return Ok(());
    }
    let state = if was_paused {
        "was paused already, since"
    } else {
        "is paused since"
    };
    println!(
        "`{name}` {state} {}. {}.",
        minute(since_ns),
        meaning(basket)
    );
    println!(
        "Leave `run` on, or keep starting `run --once`: without it nothing is sold either.\n\
         `stockwise resume {}` lets it go on.",
        crate::cli::report::shell_quote(typed)
    );
    Ok(())
}

fn told_resume(
    name: &str,
    was_paused: bool,
    basket: bool,
    kill_switch_armed: bool,
    format: OutputFormat,
) -> Result<()> {
    if format == OutputFormat::Json {
        let answer = json!({ "strategy": name, "paused": false, "was_paused": was_paused });
        println!("{}", serde_json::to_string_pretty(&answer)?);
        return Ok(());
    }
    if !was_paused {
        println!("`{name}` is not paused.");
        return Ok(());
    }
    println!(
        "`{name}` goes on. {}",
        if basket {
            "It can rebalance again from its next bar on."
        } else {
            "It can buy again at its next signal. The ones it had while it was paused are not made up for."
        }
    );
    if kill_switch_armed {
        println!("Your kill switch still refuses every purchase, also of this strategy.");
    }
    Ok(())
}

/// The name of the strategy that `typed` means, among those that `run` has traded, and whether it is a basket.
fn named(typed: &str, past: &[Past]) -> Result<(String, bool)> {
    let typed = typed.trim();
    let find = |name: &str| past.iter().rfind(|p| p.settings.name == name);
    // The name in a file first, then the file as it was given to `run`.
    let loaded = resolve_strategy_spec(typed, Qty::new(DEFAULT_ORDER_QTY)).ok();
    let found = loaded
        .and_then(|spec| find(spec.name.trim()))
        .or_else(|| find(typed))
        .or_else(|| past.iter().rfind(|p| p.settings.strategy == typed));
    let Some(found) = found else {
        let names: BTreeSet<&str> = past.iter().map(|p| p.settings.name.as_str()).collect();
        let names: Vec<String> = names.iter().map(|name| format!("`{name}`")).collect();
        if names.is_empty() {
            bail_invalid!("`run` has not traded any strategy yet, so there is none to pause");
        }
        bail_invalid!(
            "`run` has not traded a strategy `{typed}`; it knows {}",
            names.join(", ")
        );
    };
    let basket = found.settings.spec();
    let basket = basket.is_ok_and(|spec| spec.kind == StrategyKind::Rebalance);
    Ok((found.settings.name.clone(), basket))
}

pub(super) fn order_text(order: &OpenOrder) -> String {
    let name = order.instrument.to_string();
    format!(
        "BUY {} {}",
        order.qty.as_decimal().normalize(),
        name.trim_start_matches("AUTO:")
    )
}

fn minute(ns: i64) -> String {
    let at = DateTime::from_timestamp_nanos(ns);
    at.format("%-d %b %Y %H:%M UTC").to_string()
}

fn rfc3339(ns: i64) -> String {
    DateTime::from_timestamp_nanos(ns).to_rfc3339_opts(SecondsFormat::Secs, true)
}

#[cfg(test)]
#[path = "pause_tests.rs"]
mod tests;
