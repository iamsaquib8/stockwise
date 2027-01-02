//! `stockwise compare`: how far `run` has drifted from its backtest. It repeats the days on which `run`
//! traded a strategy as a backtest, and lists the trades that only one of them made.
//!
//! A trade is an order that filled, at least in part. Two trades are the same when the strategy asked for
//! them on the same bar. The paper account is only read.

use crate::cli::config::WorkspaceConfig;
use crate::cli::error::bail_invalid;
use crate::cli::own_dividends::{own_part, paid_since};
use crate::cli::pause::{PAUSED, Pause, Pauses};
use crate::cli::report::short;
use crate::cli::run_log::{self, Past, Seen};
use crate::cli::{OutputFormat, account, bhavcopy, csv_escape, figures, history, paper, runtime};
use anyhow::{Context, Result, bail};
use chrono::DateTime;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use stockwise_bus::EventEnvelope;
use stockwise_engine::loss_limit::LOST_TOO_MUCH;
use stockwise_engine::{
    CostModel, DEFAULT_ORDER_QTY, DividendSet, FillModel, FillTiming, LossLimit, OpenOrder,
    OrderTerms, PaperBackplane, PaperDividendRecord, PortfolioLedger, PriceList, Reason, Reasons,
    ReplayConfig, ReplayResult, Strategy, StrategyContext, StrategyKind, TomlStrategySpec,
    benchmark::display_money, resolve_strategy_spec, run_replay_on,
};
use stockwise_mcp::{CompareRun, Notes};
use stockwise_types::{
    Bar, Currency, Dividend, ExecutionEvent, Fill, InstrumentId, MarketEvent, Money, OrderIntent,
    Price, Qty, RiskLimits, Side, Split, StartingCash,
};
use stockwise_vault::Vault;
use stockwise_venues::frames::{self, LATE_MINUTE_NS};
use stockwise_venues::history::{Reporter, day_of, saved_dividends, session_date};
use stockwise_venues::look::{self, Looked};
use stockwise_venues::{KeylessRouter, MarketFeed, TimeFrame, waiting};

/// Below this many trades on either side the output says that they prove nothing.
const ENOUGH_TRADES: usize = 30;

/// How long after its end `run` can still wait for a daily bar.
const LATE_NS: i64 = 3_600 * 1_000_000_000;

const THOUSAND: Decimal = Decimal::ONE_THOUSAND;

/// How often the account is read again when another program writes it meanwhile.
const TRIES: usize = 3;

/// `stockwise compare` as typed. What is left out can be anything.
#[derive(Debug, Clone, Default)]
pub(super) struct Args {
    pub(super) strategy: String,
    pub(super) symbols: Option<Vec<String>>,
    pub(super) resolution: Option<String>,
    pub(super) size: Option<String>,
    pub(super) from: Option<String>,
    /// `strategy` is only a name to look for, and no file to read.
    pub(super) name_only: bool,
}

/// The whole answer, as `--json` prints it.
#[derive(Debug, Clone, Serialize)]
pub(super) struct Comparison {
    /// The paper account, once there are several.
    #[serde(skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    strategy: String,
    settings: String,
    size: Option<String>,
    resolution: String,
    symbols: Vec<String>,
    /// First and last bar compared: the day, with the time in UTC for minutes.
    pub(super) from: String,
    pub(super) to: String,
    /// How often `run` was started in that time.
    pub(super) starts: usize,
    /// Bars that ended in that time, and on how many of them `run` could trade.
    pub(super) bars: usize,
    pub(super) bars_traded: usize,
    /// One result for each currency, because each has its own cash.
    pub(super) markets: Vec<Market>,
    pub(super) notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct Market {
    pub(super) symbols: Vec<String>,
    pub(super) currency: Currency,
    /// What both begin with.
    initial_cash: Decimal,
    pub(super) run: Outcome,
    pub(super) backtest: Outcome,
    /// Trades that both made.
    pub(super) in_both: usize,
    /// Those of them with another quantity.
    pub(super) different_quantity: usize,
    pub(super) only_run: Vec<Trade>,
    pub(super) only_backtest: Vec<Trade>,
    /// Whether there are enough trades to conclude anything.
    enough_trades: bool,
    /// Set when there are not.
    pub(super) too_few_trades: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct Outcome {
    pub(super) return_pct: f64,
    final_value: Decimal,
    pub(super) trades: usize,
    pub(super) charges: Decimal,
    average_prices: Vec<AveragePrice>,
}

/// What a unit cost and brought on average.
#[derive(Debug, Clone, PartialEq, Serialize)]
struct AveragePrice {
    symbol: String,
    buy: Option<Decimal>,
    sell: Option<Decimal>,
}

/// An order that filled.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct Trade {
    pub(super) symbol: String,
    pub(super) side: Side,
    /// The bar the strategy decided on.
    pub(super) signal: String,
    signal_open_ns: i64,
    filled_ns: i64,
    pub(super) qty: Decimal,
    /// Average of its fills.
    pub(super) price: Decimal,
    charges: Decimal,
    /// Why the other one did not make it. `None` when that is not known.
    pub(super) reason: Option<String>,
    /// What the strategy sent the order for. `None` when it was not noted.
    pub(super) signal_reason: Option<String>,
    #[serde(skip)]
    instrument: InstrumentId,
    #[serde(skip)]
    value: Decimal,
    #[serde(skip)]
    decision: Decision,
}

/// The bar on which a strategy asked for an order, and what became of the order.
#[derive(Debug, Clone, PartialEq)]
struct Decision {
    id: String,
    instrument: InstrumentId,
    side: Side,
    /// The bar, which is of another symbol in a basket.
    on: InstrumentId,
    open_ns: i64,
    close_ns: i64,
    /// Why the strategy asked for it.
    why: Option<Reason>,
}

/// What makes two trades the same one: the share, whether it is a buy, and the bar.
type Key = (InstrumentId, bool, i64);

/// The paper account as it was read.
#[derive(Debug, Clone, Default)]
pub(super) struct Account {
    pub(super) ledger: PortfolioLedger,
    /// Its fills as they were made, the oldest first. The ledger has those from before a split that it knows
    /// in new shares.
    pub(super) made: Vec<Fill>,
    /// Ids of the orders that wait for a price.
    pub(super) waiting: BTreeSet<String>,
    /// What a currency that it does not have yet begins with.
    pub(super) starting_cash: StartingCash,
    /// Dividends recorded in the paper account.
    pub(super) paper_dividends: Vec<PaperDividendRecord>,
}

impl Account {
    fn read(path: &Path) -> Result<Self> {
        for _ in 0..TRIES {
            let Some(paper) = PaperBackplane::open_read_only(path)? else {
                return Ok(Self::default());
            };
            let waiting = paper.open_orders()?.into_iter();
            let mut made = paper.recent_fills(usize::MAX >> 1)?;
            made.reverse();
            let paper_dividends = paper.recorded_dividends()?;
            let read = Self {
                ledger: paper.ledger().clone(),
                made,
                waiting: waiting.map(|o| o.client_order_id).collect(),
                starting_cash: StartingCash::default(),
                paper_dividends,
            };
            if paper.is_current() {
                return Ok(read);
            }
        }
        bail!("another program is changing the paper account right now; try again")
    }

    /// The account with every fill in the shares of today, as the prices are. It only follows the splits of
    /// what was held or ordered at that time.
    fn in_new_shares(&self, splits: &[Split]) -> Result<Self> {
        // Not by `venue_order_id`: two orders can have the same.
        let key = |f: &Fill| (f.client_order_id.clone(), f.ts_ns);
        let made: BTreeMap<_, Decimal> = (self.made.iter())
            .map(|f| (key(f), f.fill_qty.as_decimal()))
            .collect();
        let mut account = self.clone();
        for fill in &mut account.ledger.fills {
            let Some(made) = made.get(&key(fill)) else {
                continue;
            };
            let qty = in_new_shares(splits, &fill.instrument, fill.ts_ns, *made);
            let off = (qty - fill.fill_qty.as_decimal()).abs();
            // Its own rounding goes by what is held, so that a closed position stays closed.
            if off * THOUSAND <= qty {
                continue;
            }
            let price = fill.notional(Decimal::ONE)?.checked_div(qty);
            fill.fill_price = Price::try_new(price.context("a split left no shares")?)?;
            fill.fill_qty = Qty::new(qty);
        }
        Ok(account)
    }

    /// What the orders in `own` got of the dividends from `from_ns` up to `until_ns` of their share.
    fn paid_to(
        &self,
        own: &BTreeSet<&str>,
        currency: Currency,
        from_ns: i64,
        until_ns: impl Fn(&InstrumentId) -> i64,
    ) -> Result<Decimal> {
        let in_time = |d: &&PaperDividendRecord| {
            d.currency == currency && (from_ns..=until_ns(&d.instrument)).contains(&d.ex_ns)
        };
        let mut sum = Decimal::ZERO;
        for paid in self.paper_dividends.iter().filter(in_time) {
            let part = own_part(paid, &self.ledger.fills, |id| own.contains(id))?;
            sum = sum
                .checked_add(part)
                .context("the dividends of the paper account are too large")?;
        }
        Ok(sum)
    }

    /// Units of `id` held once the prices of `ts_ns` were in.
    fn held(&self, id: &InstrumentId, ts_ns: i64) -> Decimal {
        held(&self.ledger.fills, id, ts_ns)
    }
}

/// `qty` shares of `ts_ns` in those of today.
fn in_new_shares(splits: &[Split], id: &InstrumentId, ts_ns: i64, qty: Decimal) -> Decimal {
    let later = splits
        .iter()
        .filter(|s| s.instrument == *id && ts_ns < s.ex_ns);
    later.filter_map(|s| s.ratio).fold(qty, |qty, ratio| {
        qty * Decimal::from(ratio.new_shares()) / Decimal::from(ratio.old_shares())
    })
}

fn held(fills: &[Fill], id: &InstrumentId, ts_ns: i64) -> Decimal {
    let fills = fills
        .iter()
        .filter(|f| f.instrument == *id && f.ts_ns <= ts_ns);
    fills.map(|f| f.side.sign() * f.fill_qty.as_decimal()).sum()
}

/// The starts of `run` that are compared, and what the user should know of the others.
#[derive(Debug, Clone)]
pub(super) struct Chosen {
    /// The oldest first, all with the same settings.
    pub(super) starts: Vec<Past>,
    pub(super) notes: Vec<String>,
    /// When the strategy was paused.
    pub(super) pauses: Vec<Pause>,
}

/// Compare what `args` ask for. What there is to say about the prices goes to `report`.
async fn comparison(
    cfg: &WorkspaceConfig,
    args: &Args,
    report: &dyn Reporter,
) -> Result<Comparison> {
    let feed = KeylessRouter::new()?;
    let vault = Vault::open(&paper::vault_dir())?;
    let prices = PriceSource {
        feed: &feed,
        vault: &vault,
        saves: true,
    };
    let mut comparison = comparison_in(cfg, args, &paper::db_path(), prices, report).await?;
    comparison.account = account::label();
    Ok(comparison)
}

/// The comparison of the strategy `name` in the account at `path`, as `compare` makes it, for a page that only reads:
/// prices that are not in the vault at `vault` are asked for and not saved. Also what there is to say about the prices.
pub(super) async fn look(
    cfg: &WorkspaceConfig,
    name: &str,
    path: &Path,
    vault: &Path,
    feed: &dyn MarketFeed,
) -> Result<(Comparison, Vec<String>)> {
    if !vault.join("catalog.db").exists() {
        bail!("no prices are saved yet");
    }
    let args = Args {
        strategy: name.into(),
        name_only: true,
        ..Args::default()
    };
    let prices = PriceSource {
        feed,
        vault: &Vault::open(vault)?,
        saves: false,
    };
    let notes = Notes::default();
    let comparison = comparison_in(cfg, &args, path, prices, &notes).await?;
    Ok((comparison, notes.take()))
}

/// Where the prices are from.
#[derive(Clone, Copy)]
struct PriceSource<'a> {
    feed: &'a dyn MarketFeed,
    vault: &'a Vault,
    /// Whether those that were missing are saved.
    saves: bool,
}

async fn comparison_in(
    cfg: &WorkspaceConfig,
    args: &Args,
    path: &Path,
    prices: PriceSource<'_>,
    report: &dyn Reporter,
) -> Result<Comparison> {
    // The history first: `run` writes to it only after the account has the fill, so the account has every
    // trade in it.
    let starts = run_log::read_all(&run_log::dir_beside(path))?;
    let account = Account {
        starting_cash: cfg.starting_cash.clone(),
        ..Account::read(path)?
    };
    let mut chosen = choose(starts, args, &account)?;
    chosen.notes.extend(charges_note(&chosen, cfg.charges));
    match Pauses::beside(path).of(&chosen.last().settings.name) {
        Ok(pauses) => chosen.pauses = pauses,
        Err(why) => chosen.notes.push(format!(
            "It is not known when the strategy was paused, so a trade can be missing without a reason: {why:#}"
        )),
    }
    let spec = chosen.last().settings.spec()?;
    let own = if spec.figure_names()?.is_empty() {
        None
    } else if prices.saves {
        let ids = chosen.last().settings.ids()?;
        let own = figures::Own::needed_by([&spec])?;
        figures::check(&spec, &ids, cfg.sec_contact.as_deref(), &own)?;
        Some(own)
    } else {
        // Their source has to be asked, and its answers are kept in files.
        bail!(
            "its rules look at dividends or figures of the company, which this page does not load"
        );
    };
    let mut loaded = load(prices, &chosen, report).await?;
    if let Some(own) = own {
        let frame = chosen.frame()?;
        let edgar = figures::edgar(cfg.sec_contact.as_deref())?;
        let sources = figures::Sources {
            feed: prices.feed,
            edgar: edgar.as_ref(),
            own: &own,
            cache: figures::cache(),
            now_ns: history::now_ns(),
        };
        let shares = loaded
            .prices
            .iter()
            .map(|p| (&p.id, p.bars.as_slice(), prices.vault));
        let (known, about) = figures::load(spec, frame.base(), shares, &sources).await?;
        loaded.figures = known.figures.as_deref().cloned();
        loaded.notes.extend(about.warnings());
    }
    compare(&chosen, &account, loaded, cfg.currency)
}

/// The comparison for the AI server, as `--json` prints it, with the messages about prices in it.
pub(super) async fn for_ai(cfg: &WorkspaceConfig, asked: CompareRun) -> Result<Value> {
    let symbols = asked.symbols.as_deref().map(super::parse_symbol_list);
    let args = Args {
        strategy: asked.strategy,
        symbols: symbols.transpose()?,
        resolution: asked.resolution,
        size: asked.size,
        from: asked.from,
        name_only: !asked.readable,
    };
    let notes = Notes::default();
    let mut answer = serde_json::to_value(comparison(cfg, &args, &notes).await?)?;
    answer["data_notes"] = serde_json::to_value(notes.take())?;
    Ok(answer)
}

pub(super) async fn run(cfg: &WorkspaceConfig, args: &Args, format: OutputFormat) -> Result<()> {
    if !account::is_named() {
        ensure_one_account(args, &account::all()?)?;
    }
    let comparison = comparison(cfg, args, &history::Terminal).await?;
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&comparison)?),
        OutputFormat::Csv => {
            for note in notes(&comparison) {
                eprintln!("note: {note}");
            }
            print!("{}", csv(&comparison));
        }
        OutputFormat::Human => print!("{}", human(&comparison)),
    }
    Ok(())
}

fn symbol_list(symbols: &[String]) -> String {
    short(&symbols.join(","))
}

/// The strategy that `args` name, when that can be loaded now.
fn loaded(args: &Args) -> Option<TomlStrategySpec> {
    let load = |typed| resolve_strategy_spec(typed, Qty::new(DEFAULT_ORDER_QTY)).ok();
    (!args.name_only).then(|| load(args.strategy.trim()))?
}

/// Refuse to guess in which of `accounts` the strategy is meant, when the user did not say and it is not only the
/// usual one, which is the first. Results of several accounts are never joined.
fn ensure_one_account(args: &Args, accounts: &[account::Account]) -> Result<()> {
    let typed = args.strategy.trim();
    let loaded = loaded(args);
    let name = loaded.as_ref().map_or(typed, |spec| spec.name.trim());
    let mut ran = Vec::new();
    for one in accounts {
        let starts = run_log::read_all(&run_log::dir_beside(&one.path))?;
        let named = |p: &Past| p.settings.strategy == typed || p.settings.name == name;
        if starts.iter().any(named) {
            ran.push(one);
        }
    }
    match &ran[..] {
        [] => Ok(()),
        [only] if only.name.is_none() => Ok(()),
        [only] => bail_invalid!(
            "`{name}` has not run in the usual account, but in {}. Add `--account {}`",
            only.text(),
            only.id()
        ),
        several => {
            let ids: Vec<&str> = several.iter().map(|a| a.id()).collect();
            bail_invalid!(
                "`{name}` has run in several paper accounts: {}. Add `--account` and one of them; their results are not joined",
                ids.join(", ")
            )
        }
    }
}

/// The starts that `args` mean: of the newest one that fits, and every other with its settings.
pub(super) fn choose(all: Vec<Past>, args: &Args, account: &Account) -> Result<Chosen> {
    let typed = args.strategy.trim();
    let loaded = loaded(args);
    let name = loaded.as_ref().map_or(typed, |spec| spec.name.trim());
    let named = |p: &Past| p.settings.strategy == typed || p.settings.name == name;

    // Orders of a `run` that did not save its settings.
    let known: BTreeSet<&str> = all.iter().flat_map(Past::order_ids).collect();
    let numbered = |id: &str| {
        let rest = id
            .strip_prefix(name)
            .and_then(|rest| rest.strip_prefix('-'));
        let rest = rest.map(|rest| rest.strip_prefix("stop-").unwrap_or(rest));
        rest.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    };
    let unknown: BTreeSet<&str> = (account.ledger.fills.iter())
        .map(|f| f.client_order_id.as_str())
        .filter(|id| !known.contains(id))
        .filter(|id| waiting::strategy_order_id(id).is_some_and(numbered))
        .collect();
    let unknown = unknown.len();

    let traded: BTreeSet<String> = all.iter().map(|p| p.settings.name.clone()).collect();
    let mut fitting: Vec<Past> = all.into_iter().filter(named).collect();
    if fitting.is_empty() {
        if unknown > 0 {
            bail_invalid!(
                "`run` made {unknown} trade(s) with `{name}`, but its settings were not saved, as in versions before \
                 this command, so they cannot be compared. Trades from the next start of `run` on can be"
            );
        }
        let others = if traded.is_empty() {
            String::new()
        } else {
            let names: Vec<String> = traded.iter().map(|n| format!("`{n}`")).collect();
            format!(". It has traded {}", names.join(", "))
        };
        bail_invalid!("`run` has not traded `{name}` yet, so there is nothing to compare{others}");
    }

    // Removing the account is how a user starts again.
    let booked: BTreeSet<&str> = (account.ledger.fills.iter())
        .map(|f| f.client_order_id.as_str())
        .collect();
    let before = fitting.len();
    fitting.retain(|p| {
        let mut ids = p.filled.iter().chain(&p.settings.last_fill);
        ids.all(|id| booked.contains(id.as_str()))
    });
    let mut notes = Vec::new();
    match before - fitting.len() {
        0 => {}
        n if fitting.is_empty() => bail_invalid!(
            "the paper account that `{name}` traded in was removed or replaced after {n} start(s) of `run`"
        ),
        n => notes.push(format!(
            "{n} earlier start(s) of `run` are left out: their paper account was removed or replaced."
        )),
    }
    if unknown > 0 {
        notes.push(format!(
            "{unknown} trade(s) with `{name}` are left out: `run` did not save them for `compare`, as in versions \
             before this command or after a write error."
        ));
    }

    let ids = args
        .symbols
        .as_deref()
        .map(runtime::parse_ids)
        .transpose()?;
    let ids = ids.map(BTreeSet::from_iter);
    let frame = args
        .resolution
        .as_deref()
        .map(history::time_frame)
        .transpose()?;
    let (from, _) = history::date_range(args.from.as_deref(), None)?;
    let asked = |p: &Past| -> Result<bool> {
        let s = &p.settings;
        let size = args.size.as_deref().map(str::trim);
        Ok(ids.as_ref().is_none_or(|ids| {
            let traded = s.ids().unwrap_or_default();
            *ids == BTreeSet::from_iter(traded)
        }) && size.is_none_or(|size| s.size.as_deref() == Some(size))
            && frame.is_none_or(|frame| TimeFrame::parse(&s.resolution) == Ok(frame))
            && from.is_none_or(|from| s.started_ns >= from))
    };
    let mut newest = None;
    for (n, past) in fitting.iter().enumerate() {
        if asked(past)? {
            newest = Some(n);
        }
    }
    let describe = |p: &Past| {
        let s = &p.settings;
        let size = s.size.as_ref().map(|size| format!(" --size {size}"));
        format!(
            "`--symbols {}{} --resolution {}` ({}, started {})",
            symbol_list(&s.symbols),
            size.unwrap_or_default(),
            s.resolution,
            s.params,
            day_of(s.started_ns)
        )
    };
    let Some(newest) = newest else {
        let last = fitting.last().map(describe).unwrap_or_default();
        bail_invalid!("`run` has not traded `{name}` like that. The last time it did with {last}");
    };
    let settings = fitting[newest].settings.clone();
    let mut others: Vec<&Past> = Vec::new();
    for past in fitting.iter().rev() {
        let new = |o: &&Past| !o.settings.same(&past.settings);
        if !past.settings.same(&settings) && others.iter().all(new) {
            others.push(past);
        }
    }
    if !others.is_empty() {
        let list: Vec<String> = others.iter().take(3).map(|p| describe(p)).collect();
        notes.push(format!(
            "`run` also traded `{name}` with other settings, which are not in here: {}.",
            list.join(", ")
        ));
    }
    if let (Some(then), Some(now)) = (&settings.file, &loaded)
        && toml::from_str::<TomlStrategySpec>(then)
            .is_ok_and(|then| settings.of_today(then) != *now)
    {
        notes.push(
            "The strategy file has changed since. The backtest uses the text that `run` used."
                .into(),
        );
    }
    let from = from.unwrap_or(i64::MIN);
    fitting.retain(|p| p.settings.same(&settings) && p.settings.started_ns >= from);
    if fitting.iter().any(|p| p.settings.risk != settings.risk) {
        notes.push(
            "The risk limits changed between starts of `run`. The backtest uses those of the last start."
                .into(),
        );
    }
    if fitting
        .iter()
        .any(|p| p.settings.max_drawdown_pct != settings.max_drawdown_pct)
    {
        notes.push(
            "`max_drawdown_pct` changed between starts of `run`. The backtest uses the one of the last start.".into(),
        );
    }
    let paid = settings.charges;
    if fitting.iter().any(|p| p.settings.charges != paid) {
        notes.push(
            "The `charges` setting changed between starts of `run`. The backtest uses the one of each start."
                .into(),
        );
    }
    Ok(Chosen {
        starts: fitting,
        notes,
        pauses: Vec::new(),
    })
}

/// Said when the settings name another price list `now` than the last start of `run` had.
fn charges_note(chosen: &Chosen, now: PriceList) -> Option<String> {
    (chosen.last().settings.charges != now).then(|| {
        "The `charges` setting has changed since. The backtest uses the charges that `run` paid."
            .into()
    })
}

/// The bars of one symbol up to the end of the comparison.
#[derive(Debug, Clone)]
pub(super) struct Prices {
    pub(super) id: InstrumentId,
    pub(super) bars: Vec<Bar>,
    pub(super) dividends: Vec<Dividend>,
    /// Whether all dividends of these days are known.
    pub(super) complete: bool,
}

/// What the backtest needs.
#[derive(Debug, Clone, Default)]
pub(super) struct Loaded {
    pub(super) prices: Vec<Prices>,
    /// Bars of symbols that the rules only look at.
    pub(super) references: Vec<Bar>,
    /// Splits since `run` first started.
    pub(super) splits: Vec<Split>,
    /// Company figures and dividends loaded for strategies that look at them.
    pub(super) figures: Option<stockwise_engine::Figures>,
    pub(super) notes: Vec<String>,
}

impl Chosen {
    fn first(&self) -> &Past {
        &self.starts[0]
    }

    fn last(&self) -> &Past {
        &self.starts[self.starts.len() - 1]
    }

    /// Bars that ended before are not compared.
    fn start_ns(&self) -> i64 {
        self.first().decides_since_ns()
    }

    fn frame(&self) -> Result<TimeFrame> {
        history::time_frame(&self.last().settings.resolution)
    }

    /// Bars that ended later are not compared.
    fn end_ns(&self, frame: TimeFrame) -> i64 {
        let last = self.last();
        let decided = last.bars.iter().map(|b| b.close_ns).max();
        match last.stopped_ns {
            Some(at_ns) => at_ns,
            // It may still be on, and wait for a bar that has just ended.
            None => (last.last_ns - late_ns(frame)).max(decided.unwrap_or(i64::MIN)),
        }
    }
}

impl Chosen {
    /// Whether `run` could know by `end_ns` that the week of `bar` was over. A week before a holiday has its last
    /// price long before that.
    fn could_know(&self, frame: TimeFrame, bar: &Bar, end_ns: i64) -> bool {
        let key = |id: &InstrumentId, open_ns| (id.canonical(), frame.key(id, open_ns));
        let own = key(&bar.instrument, bar.open_ts_ns);
        let seen = |seen: &Seen| {
            let id = seen.symbol.parse::<InstrumentId>();
            id.is_ok_and(|id| key(&id, seen.open_ns) == own)
        };
        frame != TimeFrame::W1
            || frame.decidable_ns(bar) <= end_ns
            || self.starts.iter().any(|past| past.bars.iter().any(seen))
    }
}

/// How long after its end `run` can still wait for a bar.
fn late_ns(frame: TimeFrame) -> i64 {
    match frame {
        TimeFrame::D1 => LATE_NS,
        TimeFrame::M1 => LATE_NS / 60,
        // From Friday to Saturday, when Friday was a holiday.
        TimeFrame::W1 => 48 * LATE_NS,
        _ => LATE_MINUTE_NS + LATE_NS / 60,
    }
}

async fn load(
    PriceSource { feed, vault, saves }: PriceSource<'_>,
    chosen: &Chosen,
    report: &dyn Reporter,
) -> Result<Loaded> {
    let frame = chosen.frame()?;
    // What comes after the end says whether the last bar is whole. `compare` leaves it out again.
    let more_ns = if frame.is_built() { frame.span_ns() } else { 0 };
    let end_ns = chosen.end_ns(frame).saturating_add(more_ns);
    // All of them, as `run` does: some averages depend on where they begin.
    let bars_of = async |id: &InstrumentId| -> Result<Looked> {
        bhavcopy::refuse_raw(id)?;
        if !saves {
            return look::look(feed, vault, id, frame, end_ns, report).await;
        }
        let bars = frames::load(feed, vault, id, frame, (None, Some(end_ns)), 0, report).await?;
        let (dividends, complete) = saved_dividends(vault, id, frame.base(), &bars)?;
        Ok(Looked {
            bars,
            dividends,
            complete,
        })
    };
    let mut out = Loaded::default();
    for id in chosen.last().settings.spec()?.reference_symbols()? {
        let bars = bars_of(&id).await;
        let bars = bars.with_context(|| {
            let name = short(&id.to_string());
            format!("no prices for {name}, which the rules look at")
        })?;
        out.references.extend(bars.bars);
    }
    for mut id in chosen.last().settings.ids()? {
        let Looked {
            bars,
            dividends,
            complete,
        } = bars_of(&id).await?;
        if let Some(unit) = bars.first().and_then(|b| b.instrument.unit()) {
            id = id.with_unit(unit);
        }
        if !id.is_crypto_pair() {
            let from_ns = chosen.start_ns();
            match feed.fetch_history(&id, "1d", from_ns, history::now_ns()).await {
                Ok(found) => out.splits.extend(found.splits),
                Err(e) => out.notes.push(format!(
                    "It is not known whether {} was split since `run` started. A split would show as a difference: {e}",
                    short(&id.to_string())
                )),
            }
        }
        out.prices.push(Prices {
            id,
            bars,
            dividends,
            complete,
        });
    }
    Ok(out)
}

/// Passes everything on to a strategy and notes on which bar it asked for each order.
struct Noted<'a> {
    strategy: Box<dyn Strategy>,
    /// Splits, when each buy is for a fixed number of shares. `run` bought old ones before a split.
    fixed_before: &'a [Split],
    asked: Vec<Decision>,
    /// Orders that ended without filling whole, with the reason of a refusal.
    ended: BTreeMap<String, Option<String>>,
    /// The newest bar of each symbol.
    bars: BTreeMap<InstrumentId, Bar>,
}

impl Noted<'_> {
    /// Note `intents`, each with the bar that it was decided on.
    fn note(&mut self, intents: &mut [OrderIntent], on: impl Fn(&InstrumentId) -> Option<Bar>) {
        if intents.is_empty() {
            return;
        }
        let mut why: BTreeMap<String, Reason> = self.strategy.reasons().into_iter().collect();
        for intent in intents {
            let OrderIntent::Submit {
                client_order_id,
                instrument,
                side,
                qty,
                ..
            } = intent
            else {
                continue;
            };
            let Some(bar) = on(instrument) else {
                continue;
            };
            if *side == Side::Buy {
                let (splits, old) = (self.fixed_before, qty.as_decimal());
                let new = in_new_shares(splits, instrument, bar.close_ts_ns, old);
                *qty = Qty::new(new.round_dp(8));
            }
            self.asked.push(Decision {
                id: client_order_id.clone(),
                instrument: instrument.clone(),
                side: *side,
                on: bar.instrument.clone(),
                open_ns: bar.open_ts_ns,
                close_ns: bar.close_ts_ns,
                why: why.remove(client_order_id),
            });
        }
    }
}

impl Strategy for Noted<'_> {
    fn loss_limit(&self) -> Option<LossLimit> {
        self.strategy.loss_limit()
    }

    fn name(&self) -> &str {
        self.strategy.name()
    }

    fn on_event(
        &mut self,
        env: &EventEnvelope<MarketEvent>,
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        let mut intents = self.strategy.on_event(env, ctx);
        if let MarketEvent::Bar(bar) = &env.payload {
            self.bars.insert(bar.instrument.clone(), bar.clone());
            self.note(&mut intents, |_| Some(bar.clone()));
        }
        intents
    }

    fn reasons(&self) -> Reasons {
        self.strategy.reasons()
    }

    fn on_bars_end(
        &mut self,
        now_ns: i64,
        waiting: &[OpenOrder],
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        let mut intents = self.strategy.on_bars_end(now_ns, waiting, ctx);
        // Each symbol was chosen for the signal on its own bar.
        let bars = std::mem::take(&mut self.bars);
        self.note(&mut intents, |id| bars.get(id).cloned());
        self.bars = bars;
        intents
    }

    fn on_execution(&mut self, env: &EventEnvelope<ExecutionEvent>, ctx: &StrategyContext<'_>) {
        let (id, reason) = match &env.payload {
            ExecutionEvent::Cancelled { client_order_id } => (client_order_id, None),
            ExecutionEvent::Rejected {
                client_order_id,
                reason,
            } => (client_order_id, Some(reason.clone())),
            _ => return self.strategy.on_execution(env, ctx),
        };
        self.ended.insert(id.clone(), reason);
        self.strategy.on_execution(env, ctx);
    }

    fn set_order_prefix(&mut self, prefix: &str) {
        self.strategy.set_order_prefix(prefix);
    }

    fn left_out(&self) -> Vec<String> {
        self.strategy.left_out()
    }

    fn warnings(&self) -> Vec<String> {
        self.strategy.warnings()
    }

    fn clear_warnings(&mut self) {
        self.strategy.clear_warnings();
    }
}

fn bar_time(id: &InstrumentId, frame: TimeFrame, open_ns: i64) -> String {
    if frame.is_intraday() {
        minute(open_ns)
    } else {
        session_date(id, open_ns)
    }
}

fn minute(ts_ns: i64) -> String {
    let time = DateTime::from_timestamp_nanos(ts_ns);
    time.format("%Y-%m-%d %H:%M").to_string()
}

/// The orders of `asked` that `fills` filled up to `until_ns`.
fn trades(
    asked: &[Decision],
    fills: &[Fill],
    frame: TimeFrame,
    until_ns: impl Fn(&InstrumentId) -> i64,
) -> Result<Vec<Trade>> {
    let mut by_id: BTreeMap<&str, Vec<&Fill>> = BTreeMap::new();
    for fill in fills.iter().filter(|f| f.ts_ns <= until_ns(&f.instrument)) {
        by_id.entry(&fill.client_order_id).or_default().push(fill);
    }
    let mut out = Vec::new();
    for decision in asked {
        let Some(fills) = by_id.get(decision.id.as_str()) else {
            continue;
        };
        let (mut qty, mut value, mut charges) = (Decimal::ZERO, Decimal::ZERO, Decimal::ZERO);
        for fill in fills {
            qty += fill.fill_qty.as_decimal();
            value += fill.notional(Decimal::ONE)?;
            charges += fill.fee.amount;
        }
        let instrument = decision.instrument.clone();
        out.push(Trade {
            symbol: instrument.to_string(),
            side: decision.side,
            signal: bar_time(&decision.on, frame, decision.open_ns),
            signal_open_ns: decision.open_ns,
            filled_ns: fills.iter().map(|f| f.ts_ns).min().unwrap_or_default(),
            qty,
            price: average(value, qty).unwrap_or_default(),
            charges,
            reason: None,
            signal_reason: decision.why.as_ref().map(|why| why.text.clone()),
            instrument,
            value,
            decision: decision.clone(),
        });
    }
    out.sort_by_key(|t| (t.signal_open_ns, t.filled_ns));
    Ok(out)
}

fn average(value: Decimal, qty: Decimal) -> Option<Decimal> {
    Some(value.checked_div(qty)?.round_dp(6).normalize())
}

fn outcome(
    trades: &[Trade],
    ids: &[InstrumentId],
    initial: Decimal,
    final_value: Decimal,
) -> Outcome {
    let price = |id: &InstrumentId, side: Side| {
        let of = || {
            trades
                .iter()
                .filter(|t| t.instrument == *id && t.side == side)
        };
        average(of().map(|t| t.value).sum(), of().map(|t| t.qty).sum())
    };
    let gain = (final_value - initial) * Decimal::ONE_HUNDRED;
    Outcome {
        return_pct: gain
            .checked_div(initial)
            .and_then(|pct| pct.to_f64())
            .unwrap_or(0.0),
        final_value,
        trades: trades.len(),
        charges: trades.iter().map(|t| t.charges).sum(),
        average_prices: ids
            .iter()
            .map(|id| AveragePrice {
                symbol: id.to_string(),
                buy: price(id, Side::Buy),
                sell: price(id, Side::Sell),
            })
            .collect(),
    }
}

/// What the account was worth in `currency` before `ts_ns`, holdings at what they cost.
pub(super) fn worth_before(
    ledger: &PortfolioLedger,
    starting_cash: &StartingCash,
    currency: Currency,
    ts_ns: i64,
) -> Result<Decimal> {
    let start = ledger.cash.get(&currency).copied();
    let mut cash = start.unwrap_or_else(|| starting_cash.of(currency)).amount;
    let mut then = PortfolioLedger::new();
    for fill in ledger.fills.iter().filter(|f| f.fee.currency == currency) {
        if fill.ts_ns >= ts_ns {
            cash += fill.side.sign() * fill.notional(Decimal::ONE)? + fill.fee.amount;
        } else {
            then.apply_fill(fill, currency, Decimal::ONE)?;
        }
    }
    let held = then.positions.values();
    let held = held.filter_map(|p| Some(p.net_qty() * p.avg_unit_cost()?));
    Ok((cash + held.sum::<Decimal>()).round_dp(currency.minor_scale()))
}

/// Why `run` left out a trade while the strategy was paused.
const WAS_PAUSED: &str = "the strategy was paused then";

/// Why the backtest leaves out a trade that `run` made after the user let the strategy go on.
const STAYS_STOPPED: &str =
    "the backtest had reached max_drawdown_pct before, and nobody lets a backtest go on";

/// Everything about one currency.
struct Pair<'a> {
    frame: TimeFrame,
    basket: bool,
    /// It holds only so many shares, see `max_positions`.
    picks: bool,
    starts: &'a [Past],
    pauses: &'a [Pause],
    account: &'a Account,
    tested: &'a [Bar],
    asked_by_run: Vec<Decision>,
    backtest: &'a ReplayResult,
    noted: &'a Noted<'a>,
}

impl Pair<'_> {
    fn key(&self, d: &Decision) -> Key {
        let bar = self.frame.key(&d.instrument, d.open_ns);
        (d.instrument.clone(), d.side == Side::Buy, bar)
    }

    /// Why `run` could not decide on that bar of `id`, if it could not.
    fn missed(&self, id: &InstrumentId, open_ns: i64, close_ns: i64) -> Option<String> {
        let name = id.to_string();
        let bar = self.frame.key(id, open_ns);
        let seen = |p: &Past| {
            let mut bars = p.bars.iter();
            bars.find(|b| b.symbol == name && self.frame.key(id, b.open_ns) == bar)
                .map(|b| b.traded)
        };
        let seen: Vec<bool> = self.starts.iter().filter_map(seen).collect();
        if seen.contains(&true) {
            return None;
        }
        if !seen.is_empty() {
            return Some(
                "`run` got that price too late to trade on it, for example because the computer slept"
                    .into(),
            );
        }
        let when = match self.frame {
            TimeFrame::D1 => "at the close",
            TimeFrame::M1 => "at the end of that minute",
            TimeFrame::W1 => "when that week was over",
            _ => "at the end of that bar",
        };
        let mut unsure = false;
        for past in self.starts {
            if close_ns <= past.settings.started_ns {
                continue;
            }
            match past.stopped_ns {
                Some(at_ns) if close_ns > at_ns => {}
                Some(at_ns) if close_ns > at_ns - late_ns(self.frame) => {
                    return Some("`run` was stopped before it had the closing price".into());
                }
                // It crashed, or it went on and could not write any more.
                None if close_ns > past.last_ns => unsure = true,
                _ => return Some(format!("`run` was on {when}, but got no price of that bar")),
            }
        }
        Some(if unsure {
            format!("`run` was not on {when}, or could not save that it was")
        } else {
            format!("`run` was not on {when}")
        })
    }

    fn why_not_run(&self, trade: &Trade) -> Option<String> {
        let d = &trade.decision;
        // A basket decides once all of its symbols have the price of that day.
        let day = self.frame.key(&d.instrument, d.open_ns);
        let bars = self.tested.iter().filter(|b| {
            let same = self.frame.key(&b.instrument, b.open_ts_ns) == day;
            same && (self.basket || b.instrument == d.on)
        });
        let missed = |b: &Bar| self.missed(&b.instrument, b.open_ts_ns, b.close_ts_ns);
        if let Some(why) = bars.filter_map(missed).next() {
            return Some(why);
        }
        let key = self.key(d);
        if let Some(asked) = self.asked_by_run.iter().find(|a| self.key(a) == key) {
            let mut ended = self.starts.iter().filter_map(|p| p.ended.get(&asked.id));
            let filled = |f: &Fill| f.client_order_id == asked.id;
            let reason = ended.next().cloned().flatten();
            let paused = self.pauses.iter().any(|p| p.ended.contains(&asked.id));
            return Some(if self.account.ledger.fills.iter().any(filled) {
                "`run` made it too, but after the last bar compared".into()
            } else if reason.as_deref() == Some(PAUSED) || paused {
                WAS_PAUSED.into()
            } else if let Some(reason) = reason {
                format!("the paper account refused it: {reason}")
            } else if self.account.waiting.contains(&asked.id) {
                "the order of `run` still waits for a price".into()
            } else {
                "the order of `run` ended without a fill".into()
            });
        }
        // A paused basket asks for nothing. `run --once` can decide long after the close.
        if self.basket && self.paused(d.close_ns, trade.filled_ns) {
            return Some(WAS_PAUSED.into());
        }
        let held = self.account.held(&d.instrument, d.close_ns);
        self.position_reason("the paper account", d.side, held)
    }

    fn paused(&self, from_ns: i64, to_ns: i64) -> bool {
        self.pauses.iter().any(|p| p.meets(from_ns, to_ns))
    }

    fn why_not_backtest(&self, trade: &Trade) -> Option<String> {
        let d = &trade.decision;
        let key = self.key(d);
        if let Some(asked) = self.noted.asked.iter().find(|a| self.key(a) == key) {
            let cut = &self.backtest.volume.cut;
            let locked = &self.backtest.volume.locked;
            return match self.noted.ended.get(&asked.id) {
                Some(Some(reason)) if reason == LOST_TOO_MUCH => Some(STAYS_STOPPED.into()),
                Some(Some(reason)) => Some(format!("the backtest refused it: {reason}")),
                _ if locked.iter().any(|l| l.client_order_id == asked.id) => Some(
                    if started_by(self.starts, &d.id).is_some_and(|p| p.settings.price_limits) {
                        "the share was locked at its price limit on that day".into()
                    } else {
                        "the share was locked at its price limit on that day, which `run` did not look at then"
                            .into()
                    },
                ),
                _ if cut.iter().any(|c| c.client_order_id == asked.id) => Some(
                    if started_by(self.starts, &d.id).is_some_and(|p| p.settings.by_volume) {
                        "too little was traded for the volume limit of the backtest".into()
                    } else {
                        "too little was traded for the volume limit of a backtest, which `run` did not have then"
                            .into()
                    },
                ),
                _ => None,
            };
        }
        let stopped = self.backtest.stopped_buying.as_ref();
        if self.basket && stopped.is_some_and(|stopped| stopped.at_ns <= d.close_ns) {
            return Some(STAYS_STOPPED.into());
        }
        if self.basket {
            // `run` cannot know what an earlier start had decided.
            let first = |p: &Past| p.bars.iter().filter(|b| b.traded).map(|b| b.open_ns).min();
            let anew = self.starts.iter().flat_map(|p| {
                let after = |at_ns: &i64| {
                    let later = p.bars.iter().filter(|b| b.traded && b.close_ns > *at_ns);
                    later.map(|b| b.open_ns).min()
                };
                p.anew_ns.iter().filter_map(after)
            });
            let restarts: BTreeSet<i64> = self
                .starts
                .iter()
                .skip(1)
                // `run --once` goes on where the last start ended, and notes when it cannot.
                .filter(|p| !p.settings.once)
                .filter_map(first)
                .chain(anew)
                .collect();
            let day = |ns| self.frame.key(&d.instrument, ns);
            return restarts.into_iter().any(|ns| day(ns) == day(d.open_ns)).then(|| {
                "`run` brings a basket back to its weights after each start and each split, a backtest only once".into()
            });
        }
        let held = held(&self.backtest.fills, &d.instrument, d.close_ns);
        self.position_reason("the backtest", d.side, held)
    }

    /// The strategies here buy when they hold nothing, and sell only what they hold.
    fn position_reason(&self, who: &str, side: Side, held: Decimal) -> Option<String> {
        match side {
            _ if self.basket => None,
            Side::Buy if held > Decimal::ZERO => {
                Some(format!("{who} already held {}", held.normalize()))
            }
            Side::Sell if held <= Decimal::ZERO => Some(format!("{who} held none to sell")),
            Side::Buy if self.picks => Some(format!(
                "{who} had no room for it (max_positions), or its price of that day came later"
            )),
            _ => None,
        }
    }

    /// Compare trades that were decided on the same bar. Returns the rest of each, and how many are in
    /// both and how many of those have another quantity.
    fn split(&self, run: &[Trade], tested: &[Trade]) -> (Vec<Trade>, Vec<Trade>, usize, usize) {
        let mut left: BTreeMap<Key, Vec<&Trade>> = BTreeMap::new();
        for trade in run.iter().rev() {
            left.entry(self.key(&trade.decision))
                .or_default()
                .push(trade);
        }
        let (mut only_backtest, mut both, mut different) = (Vec::new(), 0, 0);
        for trade in tested {
            let same = left.get_mut(&self.key(&trade.decision));
            match same.and_then(Vec::pop) {
                Some(same) => {
                    both += 1;
                    different += usize::from(same.qty != trade.qty);
                }
                None => only_backtest.push(Trade {
                    reason: self.why_not_run(trade),
                    ..trade.clone()
                }),
            }
        }
        let mut only_run: Vec<Trade> = left.into_values().flatten().cloned().collect();
        only_run.sort_by_key(|t| (t.signal_open_ns, t.filled_ns));
        for trade in &mut only_run {
            trade.reason = self.why_not_backtest(trade);
        }
        (only_run, only_backtest, both, different)
    }
}

/// What the fills of `run` made of `initial`, and the units it sold without having bought them.
fn run_value(
    fills: &[Fill],
    initial: Money,
    last: &BTreeMap<InstrumentId, Price>,
) -> Result<(Decimal, BTreeMap<InstrumentId, Decimal>)> {
    let mut ledger = PortfolioLedger::new();
    ledger.deposit(initial)?;
    let mut foreign: BTreeMap<InstrumentId, Decimal> = BTreeMap::new();
    for fill in fills {
        let mut fill = fill.clone();
        let own = ledger
            .position(&fill.instrument)
            .map_or(Decimal::ZERO, |p| p.net_qty());
        let qty = fill.fill_qty.as_decimal();
        // Less than that is rounding after a reverse split.
        if fill.side == Side::Sell && qty > own && (qty - own) * THOUSAND > qty {
            *foreign.entry(fill.instrument.clone()).or_default() += qty - own;
            if own <= Decimal::ZERO {
                continue;
            }
            fill.fill_qty = Qty::new(own);
            fill.fee.amount = fill.fee.amount * own / qty;
        }
        ledger.apply_fill(&fill, initial.currency, Decimal::ONE)?;
    }
    Ok((ledger.equity(initial.currency, last)?, foreign))
}

/// `prices` by currency, in the order of the symbols. Those of one currency share its cash, also when their
/// charges differ.
fn by_currency(prices: Vec<Prices>, fallback: Currency) -> Vec<(Currency, Vec<Prices>)> {
    let mut out: Vec<(Currency, Vec<Prices>)> = Vec::new();
    for one in prices {
        let currency = one.id.infer_currency(fallback);
        match out.iter_mut().find(|(c, _)| *c == currency) {
            Some((_, list)) => list.push(one),
            None => out.push((currency, vec![one])),
        }
    }
    out
}

pub(super) fn compare(
    chosen: &Chosen,
    account: &Account,
    loaded: Loaded,
    fallback: Currency,
) -> Result<Comparison> {
    let Loaded {
        prices,
        references,
        splits,
        figures,
        notes: found,
    } = loaded;
    let account = &account.in_new_shares(&splits)?;
    let (settings, frame) = (&chosen.last().settings, chosen.frame()?);
    let mut spec = settings.spec()?.with_references(references);
    if let Some(figures) = figures {
        spec = spec.with_figures(figures);
    }
    let start_ns = chosen.start_ns();
    let end_ns = chosen.end_ns(frame);
    let compared = |b: &&Bar| {
        b.close_ts_ns > start_ns && b.close_ts_ns <= end_ns && chosen.could_know(frame, b, end_ns)
    };
    let all: Vec<&Bar> = prices
        .iter()
        .flat_map(|p| &p.bars)
        .filter(compared)
        .collect();
    let (Some(first), Some(last)) = (
        all.iter().min_by_key(|b| b.open_ts_ns),
        all.iter().max_by_key(|b| b.open_ts_ns),
    ) else {
        bail_invalid!(
            "no bar has ended while `run` traded `{}` since {}, so there is nothing to compare yet",
            settings.name,
            minute(start_ns)
        );
    };
    let [from, to] = [first, last].map(|b| bar_time(&b.instrument, frame, b.open_ts_ns));
    let in_time: BTreeSet<(String, i64)> = (chosen.starts.iter())
        .flat_map(|p| p.bars.iter().filter(|b| b.traded))
        .filter_map(|b| {
            Some((
                b.symbol.clone(),
                frame.key(&b.symbol.parse().ok()?, b.open_ns),
            ))
        })
        .collect();
    let traded = |b: &&&Bar| {
        let key = frame.key(&b.instrument, b.open_ts_ns);
        in_time.contains(&(b.instrument.to_string(), key))
    };
    let (bars, bars_traded) = (all.len(), all.iter().filter(traded).count());

    let mut notes = [&chosen.notes[..], &found].concat();
    notes.extend(
        splits
            .iter()
            .map(|s| split_note(s, spec.order_qty.is_some())),
    );
    let mut markets = Vec::new();
    for (currency, prices) in by_currency(prices, fallback) {
        let market = Test {
            chosen,
            account,
            spec: &spec,
            splits: &splits,
            risk: settings.risk,
            frame,
            start_ns,
            end_ns,
        };
        markets.extend(market.compare(currency, prices, &mut notes)?);
    }
    notes.extend(others_note(chosen, account, start_ns, end_ns));
    Ok(Comparison {
        account: None,
        strategy: settings.name.clone(),
        settings: settings.params.clone(),
        size: settings.size.clone(),
        resolution: settings.resolution.clone(),
        symbols: settings.symbols.clone(),
        from,
        to,
        starts: chosen.starts.len(),
        bars,
        bars_traded,
        markets,
        notes,
    })
}

/// What a split did to the numbers.
fn split_note(split: &Split, fixed: bool) -> String {
    let name = short(&split.instrument.to_string());
    let day = day_of(split.ex_ns);
    match split.ratio {
        None => format!(
            "The price source restated the prices of {name} from before {day} without a clear ratio, for example after \
             a spin-off. The prices that `run` paid before that day do not fit those of the backtest."
        ),
        Some(ratio) => format!(
            "{name} was split {ratio} on {day}. Trades from before are shown in new shares. {}",
            if fixed {
                "The backtest buys the fixed size in old shares until that day, as `run` did."
            } else {
                "`run` rounded their size to whole old shares, and the backtest rounds to whole new ones."
            }
        ),
    }
}

/// Trades of others in the account, which change what `run` has to trade with.
fn others_note(chosen: &Chosen, account: &Account, start_ns: i64, end_ns: i64) -> Option<String> {
    let own: BTreeSet<&str> = chosen.starts.iter().flat_map(Past::order_ids).collect();
    let ids = chosen.last().settings.ids().unwrap_or_default();
    let mut others: BTreeMap<&str, bool> = BTreeMap::new();
    for fill in &account.ledger.fills {
        let id = fill.client_order_id.as_str();
        if (start_ns..=end_ns).contains(&fill.ts_ns) && !own.contains(id) {
            *others.entry(id).or_default() |= ids.contains(&fill.instrument);
        }
    }
    let same = others.values().filter(|same| **same).count();
    (!others.is_empty()).then(|| {
        format!(
            "{} other trade(s) were made in the same paper account, {same} of them in these symbols. They change \
             what `run` holds and can spend, and the backtest does not know them.",
            others.len()
        )
    })
}

/// What is the same for every market.
struct Test<'a> {
    chosen: &'a Chosen,
    account: &'a Account,
    spec: &'a TomlStrategySpec,
    splits: &'a [Split],
    risk: RiskLimits,
    frame: TimeFrame,
    start_ns: i64,
    end_ns: i64,
}

impl Test<'_> {
    /// `None` when no bar of this market has ended.
    fn compare(
        &self,
        currency: Currency,
        prices: Vec<Prices>,
        notes: &mut Vec<String>,
    ) -> Result<Option<Market>> {
        let ids: Vec<InstrumentId> = prices.iter().map(|p| p.id.clone()).collect();
        // Paper trading now credits ex-date dividends, matching `backtest`.
        let mut dividends = DividendSet::new(true);
        let mut bars = Vec::new();
        for one in prices {
            if !one.id.is_crypto_pair() {
                dividends.add(&one.id, one.dividends, one.complete);
            }
            bars.extend(one.bars);
        }
        let (frame, end_ns) = (self.frame, self.end_ns);
        bars.retain(|b| b.close_ts_ns <= end_ns && self.chosen.could_know(frame, b, end_ns));
        // As in a backtest: those that end together keep the order of the symbols.
        bars.sort_by_key(|b| b.close_ts_ns);
        let tested = bars.split_off(bars.partition_point(|b| b.close_ts_ns <= self.start_ns));
        let ended = |id: &&InstrumentId| tested.iter().any(|b| b.instrument == **id);
        for id in ids.iter().filter(|id| !ended(id)) {
            let name = short(&id.to_string());
            notes.push(format!(
                "No bar of {name} has ended yet, so it is left out."
            ));
        }
        if tested.is_empty() {
            return Ok(None);
        }

        // The cash of the account has the dividends since then in it.
        let worth = worth_before(
            &self.account.ledger,
            &self.account.starting_cash,
            currency,
            self.start_ns,
        )?
        .checked_sub(paid_since(
            &self.account.paper_dividends,
            currency,
            self.start_ns,
        )?)
        .context("the dividends of the paper account are too large")?;
        let initial = Money::new(worth.round_dp(currency.minor_scale()), currency);
        if initial.amount <= Decimal::ZERO {
            bail_invalid!(
                "the paper account had no money in {} when `run` started, so a backtest cannot begin with the same",
                currency.code()
            );
        }
        let events = |bars: &[Bar]| -> Vec<MarketEvent> {
            bars.iter().cloned().map(MarketEvent::Bar).collect()
        };
        let (earlier, events) = (events(&bars), events(&tested));
        let config = ReplayConfig {
            initial_cash: initial,
            // Not used: each instrument has its own.
            cost_model: CostModel::none(),
            risk_limits: self.risk,
            allow_short: false,
            fill_timing: FillTiming::default(),
            fill_model: FillModel::default(),
            dividends,
        };
        let mut noted = Noted {
            strategy: self.spec.build_warm(&earlier, initial)?,
            fixed_before: if self.spec.order_qty.is_some() {
                self.splits
            } else {
                &[]
            },
            asked: Vec::new(),
            ended: BTreeMap::new(),
            bars: BTreeMap::new(),
        };
        let terms = OrderTerms::Dated {
            fallback: currency,
            charges: (self.chosen.starts.iter())
                .map(|p| (p.decides_since_ns(), p.settings.charges))
                .collect(),
        };
        let backtest = run_replay_on(&mut noted, &earlier, &events, &config, terms)
            .with_context(|| format!("the backtest of `{}` failed", self.spec.name))?;

        let last: BTreeMap<InstrumentId, &Bar> =
            tested.iter().map(|b| (b.instrument.clone(), b)).collect();
        let until_ns = |id: &InstrumentId| {
            let bar = last.get(id).or_else(|| {
                let mut same = last.iter();
                let same = same.find(|(one, _)| one.canonical() == id.canonical());
                same.map(|(_, bar)| bar)
            });
            bar.map_or(i64::MIN, |b| b.close_ts_ns)
        };
        let side = Pair {
            frame: self.frame,
            basket: self.spec.kind == StrategyKind::Rebalance,
            picks: self.spec.max_positions.is_some(),
            starts: &self.chosen.starts,
            pauses: &self.chosen.pauses,
            account: self.account,
            tested: &tested,
            asked_by_run: asked_by_run(&self.chosen.starts, &ids)?,
            backtest: &backtest,
            noted: &noted,
        };
        let ledger = &self.account.ledger;
        let by_run = trades(&side.asked_by_run, &ledger.fills, self.frame, until_ns)?;
        let by_test = trades(&noted.asked, &backtest.fills, self.frame, until_ns)?;
        let (only_run, only_backtest, in_both, different_quantity) = side.split(&by_run, &by_test);

        let own_ids: BTreeSet<&str> = by_run.iter().map(|t| t.decision.id.as_str()).collect();
        let own: Vec<Fill> = (ledger.fills.iter())
            .filter(|f| own_ids.contains(f.client_order_id.as_str()))
            .filter(|f| f.ts_ns <= until_ns(&f.instrument))
            .cloned()
            .collect();
        let closes = last.iter().map(|(id, b)| (id.clone(), b.close)).collect();
        let (value, foreign) = run_value(&own, initial, &closes)?;
        let paid = (self.account).paid_to(&own_ids, currency, self.start_ns, until_ns)?;
        let value = value
            .checked_add(paid)
            .context("the dividends of the paper account are too large")?;
        for (id, qty) in foreign {
            notes.push(format!(
                "`run` also sold {} {} that it had not bought itself. They are not in its return.",
                qty.normalize(),
                short(&id.to_string())
            ));
        }
        for id in &ids {
            let held = self.account.held(id, self.start_ns);
            if !held.is_zero() {
                notes.push(format!(
                    "The paper account already held {} {} when `run` first started. The backtest starts without them.",
                    held.normalize(),
                    short(&id.to_string())
                ));
            }
        }
        let tested = backtest.total_dividends;
        if !paid.is_zero() || !tested.is_zero() {
            let text = |amount| format!("{} {}", display_money(amount, currency), currency.code());
            notes.push(if paid.is_zero() {
                format!(
                    "The return of the backtest includes {} of dividends. The paper account booked none for the \
                     shares of `run` in this time.",
                    text(tested)
                )
            } else {
                format!(
                    "The returns include dividends: {} for `run` and {} for the backtest.",
                    text(paid),
                    text(tested)
                )
            });
        }
        if !backtest.volume.cut.is_empty() {
            notes.push(format!(
                "{} order(s) of the backtest got less than they wanted, because it fills only a part of a bar's \
                 volume. `run` {}.",
                backtest.volume.cut.len(),
                match self.chosen.starts.iter().filter(|p| p.settings.by_volume).count() {
                    0 => "had no such limit in the version that ran then",
                    n if n == self.chosen.starts.len() => "has the same limit",
                    _ => "has the same limit since an update, and its first starts had none",
                }
            ));
        }
        let enough = by_run.len().min(by_test.len()) >= ENOUGH_TRADES;
        let too_few = (!enough).then(|| {
            format!(
                "Too few trades to conclude anything: `run` made {} and the backtest {}. With fewer than \
                 {ENOUGH_TRADES} each, chance alone can explain the difference.",
                by_run.len(),
                by_test.len()
            )
        });
        Ok(Some(Market {
            symbols: ids.iter().map(ToString::to_string).collect(),
            currency,
            initial_cash: initial.amount,
            run: outcome(&by_run, &ids, initial.amount, value),
            backtest: outcome(&by_test, &ids, initial.amount, backtest.final_equity),
            in_both,
            different_quantity,
            only_run,
            only_backtest,
            enough_trades: enough,
            too_few_trades: too_few,
        }))
    }
}

/// The start of `run` that sent the order `id`, which is named after the time it loaded its prices.
fn started_by<'a>(starts: &'a [Past], id: &str) -> Option<&'a Past> {
    let (time, _) = id.strip_prefix("run-")?.split_once('-')?;
    let loaded_ns: i64 = time.parse().ok()?;
    let before = starts.iter().filter(|p| p.settings.started_ns <= loaded_ns);
    before.max_by_key(|p| p.settings.started_ns)
}

/// The orders of `run` in `ids`, with the bars they were decided on.
fn asked_by_run(starts: &[Past], ids: &[InstrumentId]) -> Result<Vec<Decision>> {
    let mut out = Vec::new();
    for bar in starts.iter().flat_map(|p| &p.bars) {
        for order in &bar.orders {
            let instrument: InstrumentId = order.symbol.parse()?;
            if ids.contains(&instrument) {
                out.push(Decision {
                    id: order.id.clone(),
                    instrument,
                    side: order.side,
                    on: bar.symbol.parse()?,
                    open_ns: bar.open_ns,
                    close_ns: bar.close_ns,
                    why: order.reason.clone(),
                });
            }
        }
    }
    Ok(out)
}

/// Everything the user should know beside the numbers, the most important first.
fn notes(c: &Comparison) -> impl Iterator<Item = &String> {
    let few = c.markets.iter().filter_map(|m| m.too_few_trades.as_ref());
    few.chain(&c.notes)
}

const CSV_HEADER: &str =
    "made_by,symbol,side,signal,filled_ns,qty,price,charges,currency,reason,signal_reason\n";

/// One row per trade that only one of them made.
fn csv(c: &Comparison) -> String {
    let mut out = CSV_HEADER.to_string();
    for m in &c.markets {
        let run = m.only_run.iter().map(|t| ("run", t));
        let tested = m.only_backtest.iter().map(|t| ("backtest", t));
        for (who, t) in run.chain(tested) {
            out.push_str(&format!(
                "{who},{},{:?},{},{},{},{},{},{},{},{}\n",
                csv_escape(&t.symbol),
                t.side,
                t.signal,
                t.filled_ns,
                t.qty,
                t.price,
                t.charges,
                m.currency.code(),
                csv_escape(t.reason.as_deref().unwrap_or_default()),
                csv_escape(t.signal_reason.as_deref().unwrap_or_default())
            ));
        }
    }
    out
}

/// `text` after `head`, wrapped to 80 columns.
fn wrapped(head: &str, text: &str) -> String {
    let mut out = head.to_string();
    let mut used = head.chars().count();
    for word in text.split_whitespace() {
        let len = word.chars().count();
        if used + 1 + len > 80 && used > 6 {
            out.push_str("\n     ");
            used = 5;
        }
        out.push(' ');
        out.push_str(word);
        used += 1 + len;
    }
    out.push('\n');
    out
}

fn human(c: &Comparison) -> String {
    let size = c.size.as_ref().map(|s| format!(", size {s}"));
    let mut out = format!(
        "{} on {}: `run` and its backtest\n",
        c.strategy,
        symbol_list(&c.symbols)
    );
    out.push_str(&wrapped(
        "  Settings :",
        &format!(
            "{}{}, {} bars",
            c.settings,
            size.unwrap_or_default(),
            c.resolution
        ),
    ));
    out.push_str(&wrapped("  Period   :", &format!("{} to {}", c.from, c.to)));
    out.push_str(&wrapped(
        "  `run`    :",
        &format!(
            "started {} time(s), on for {} of {} bars",
            c.starts, c.bars_traded, c.bars
        ),
    ));
    for m in &c.markets {
        out.push_str(&market_text(m, c.markets.len() > 1));
    }
    if !c.notes.is_empty() {
        out.push_str("\n  Notes\n");
        for note in &c.notes {
            out.push_str(&wrapped("   -", note));
        }
    }
    out.push_str(
        "\n  Paper trading and backtests are simulations. Neither predicts later results.\n",
    );
    out
}

fn market_text(m: &Market, named: bool) -> String {
    let code = m.currency.code();
    let mut out = String::from("\n");
    if named {
        out.push_str(&format!("  {}, in {code}\n", symbol_list(&m.symbols)));
    }
    let mut row = |label: &str, cells: [String; 3]| {
        let [run, tested, gap] = cells;
        out.push_str(&format!("  {label:<26}{run:>16}{tested:>16}{gap:>16}\n"));
    };
    row("", ["RUN", "BACKTEST", "DIFFERENCE"].map(String::from));
    let (a, b) = (&m.run, &m.backtest);
    let gap = apart(a.return_pct, b.return_pct);
    row(
        "Return",
        [
            format!("{}%", points(a.return_pct)),
            format!("{}%", points(b.return_pct)),
            format!("{}{gap:.2}", if gap > Decimal::ZERO { "+" } else { "" }),
        ],
    );
    let gap = a.trades as i64 - b.trades as i64;
    row(
        "Trades (filled orders)",
        [
            a.trades.to_string(),
            b.trades.to_string(),
            match gap {
                0 => "0".into(),
                gap => format!("{gap:+}"),
            },
        ],
    );
    let money = |d| display_money(d, m.currency);
    row(
        &format!("Charges, {code}"),
        [
            money(a.charges),
            money(b.charges),
            signed(a.charges - b.charges, &money),
        ],
    );
    for (a, b) in a.average_prices.iter().zip(&b.average_prices) {
        for (what, a_price, b_price) in [("bought", a.buy, b.buy), ("sold", a.sell, b.sell)] {
            if a_price.is_none() && b_price.is_none() {
                continue;
            }
            let cell = |p: Option<Decimal>| p.map_or("-".into(), price);
            let gap = a_price.zip(b_price);
            let gap = gap.map_or("-".into(), |(a, b)| {
                signed(a - b, &|gap| format!("{gap:.*}", digits(a)))
            });
            let label = format!("{} {what} at", short(&a.symbol));
            row(&label, [cell(a_price), cell(b_price), gap]);
        }
    }
    let different = match m.different_quantity {
        0 => String::new(),
        n => format!(", {n} of them with another quantity"),
    };
    out.push_str(&format!(
        "\n  Both made {} of these trades{different}.\n",
        m.in_both
    ));
    for (who, trades) in [("`run`", &m.only_run), ("the backtest", &m.only_backtest)] {
        if trades.is_empty() {
            out.push_str(&format!("  Only {who} made: none\n"));
            continue;
        }
        out.push_str(&format!(
            "  Only {who} made ({}), by the bar of the signal\n",
            trades.len()
        ));
        for t in trades {
            let what = format!(
                "    {} {} {} {} at {}{}:",
                t.signal,
                if t.side == Side::Buy { "BUY" } else { "SELL" },
                t.qty.normalize(),
                short(&t.symbol),
                price(t.price),
                (t.signal_reason.as_ref()).map_or_else(String::new, |why| format!(" ({why})"))
            );
            let why = t.reason.as_deref().unwrap_or("the reason is not known");
            out.push_str(&wrapped(&what, why));
        }
    }
    if let Some(few) = &m.too_few_trades {
        out.push('\n');
        out.push_str(&wrapped(" ", few));
    }
    out
}

/// Digits after the point that show a price well.
fn digits(price: Decimal) -> usize {
    if price < Decimal::TEN { 4 } else { 2 }
}

fn price(price: Decimal) -> String {
    format!("{price:.*}", digits(price))
}

/// `value` as it is printed, with two digits.
pub(super) fn printed(value: f64) -> Decimal {
    points(value).parse().unwrap_or_default()
}

/// How many points `a` is above `b`, for a reader who sees both with two digits.
pub(super) fn apart(a: f64, b: f64) -> Decimal {
    printed(a) - printed(b)
}

/// Percent points, without a minus sign when they round to nothing.
fn points(value: f64) -> String {
    let text = format!("{value:.2}");
    if text == "-0.00" { "0.00".into() } else { text }
}

/// `text` of an amount with its sign.
fn signed(amount: Decimal, text: &impl Fn(Decimal) -> String) -> String {
    let text = text(amount.abs());
    if !text.bytes().any(|b| (b'1'..=b'9').contains(&b)) {
        return text;
    }
    format!("{}{text}", if amount < Decimal::ZERO { '-' } else { '+' })
}

#[cfg(test)]
#[path = "run_compare_tests.rs"]
pub(super) mod tests;
