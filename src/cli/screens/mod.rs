//! `stockwise screen`: what a basket file would choose from a list today, and why. Every screen is saved, with the
//! symbols that were left out, so that there is a list of each day that nobody chose afterwards.

mod list;
pub(super) mod once;
mod output;
mod score;

use crate::cli::config::WorkspaceConfig;
use crate::cli::error::bail_invalid;
use crate::cli::figures::{Own, Sources};
use crate::cli::history::{DAY_NS, now_ns};
use crate::cli::report::short;
use crate::cli::signals::prices::{Loaded, day_text, load};
use crate::cli::symbol_file::{CHOSEN_ON, SymbolFile};
use crate::cli::{OutputFormat, account, exchange_time, figures, holdings, paper, symbols};
use anyhow::{Context, Result, bail};
use chrono::{Datelike, NaiveDate};
use clap::{ArgGroup, Args, Subcommand};
use rust_decimal::Decimal;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::{ErrorKind, Read, Seek, Write};
use std::path::{Path, PathBuf};
use stockwise_bus::holidays::{
    ExtraDays, closed_holiday, exchange_date, is_trading_day, session_window_ns,
};
use stockwise_bus::hours::{close_final_ns, session_ns};
use stockwise_engine::price_limit::LimitDay;
use stockwise_engine::screen::{
    check_screen, days_to_sell, in_one_currency, locked, usual_turnover,
};
use stockwise_engine::screen_log::SCREEN_FORMAT;
use stockwise_engine::{
    DEFAULT_ORDER_QTY, Judged, KeptAs, ListKind, SavedFigure, SavedPart, SavedRow, SavedScreen,
    ScreenLog, Status, TomlStrategySpec, extension, judge, resolve_strategy_spec,
};
use stockwise_types::{Bar, Currency, InstrumentId, Qty, StartingCash};
use stockwise_vault::{SegmentKind, Vault};
use stockwise_venues::edgar::Edgar;
use stockwise_venues::{KeylessRouter, MarketFeed, route_venue};

/// Symbols load one after another, so a longer list would take hours the first time.
const MAX_SYMBOLS: usize = 500;
/// How many days back the newest price may be looked for. Older ones are refused anyway.
const LOOK_BACK_DAYS: i64 = 30;
/// The turnover needs so many bars, whatever the rule looks at.
const LEAST_BARS: usize = 21;
const KIND: SegmentKind = SegmentKind::Bars1d;
/// The name under which holdings are shown.
const HOLDINGS: &str = "your holdings";

/// Choose shares, funds and coins by your own rule.
#[derive(Debug, Clone, Subcommand)]
pub enum ScreenCommand {
    /// Show which symbols of a list a basket file would choose after the last finished day, and why. The
    /// screen is saved with the whole list.
    #[command(
        after_help = "Example: stockwise screen check examples/strategies/screen_momentum.toml --file my-list.txt"
    )]
    Check(CheckArgs),
    /// Show the saved screens, newest first. Nothing changes or deletes them.
    #[command(after_help = "Example: stockwise screen list --symbols INFY.NS")]
    List {
        /// Only screens with these symbols, comma separated, and what became of them.
        #[arg(long, value_delimiter = ',')]
        symbols: Vec<String>,
        /// Only this basket file with the settings it has now.
        #[arg(long)]
        strategy: Option<String>,
    },
    /// Show whether symbols with a high rank did better than the rest of the same list, in the past and since your first
    /// saved screen.
    #[command(
        after_help = "Example: stockwise screen score examples/strategies/screen_momentum.toml --file my-list.txt"
    )]
    Score(ScoreArgs),
    /// Load company figures from a file of your own, for companies that the SEC does not have.
    #[command(after_help = "Example: stockwise screen figures import my-figures.csv")]
    Figures {
        /// What to do with them.
        #[command(subcommand)]
        action: FiguresCommand,
    },
}

/// What `screen score` is asked for.
#[derive(Debug, Clone, Args)]
#[command(group(ArgGroup::new("one_list").required(true).args(["symbols", "group", "file"])))]
pub struct ScoreArgs {
    /// A `.toml` file with `kind = "rebalance"` and `rank_by`.
    strategy: String,
    /// The symbols of the list, comma separated.
    #[arg(long, value_delimiter = ',')]
    symbols: Vec<String>,
    /// The list is this group in `stockwise.toml`.
    #[arg(long, value_name = "NAME")]
    group: Option<String>,
    /// The list is this text file.
    #[arg(long, value_name = "LIST")]
    file: Option<PathBuf>,
    /// First day of the past to test (`YYYY-MM-DD`). Default: 5 years ago.
    #[arg(long)]
    from: Option<String>,
}

/// Company figures of the user.
#[derive(Debug, Clone, Subcommand)]
pub enum FiguresCommand {
    /// Load a CSV file with a column `symbol` and columns such as `roe` and `revenue_growth`.
    ///
    /// A column `published` has the day on which the figures came out. Without it they count from tomorrow on, and a
    /// backtest of earlier days does not know them. You have to be allowed to use the file.
    #[command(after_help = "Example: stockwise screen figures import my-figures.csv")]
    Import {
        /// The CSV or .xlsx file.
        file: PathBuf,
        /// Forget everything that was loaded before.
        #[arg(long)]
        replace: bool,
    },
    /// Show what you loaded.
    #[command(after_help = "Example: stockwise screen figures list")]
    List,
}

/// What `screen check` is asked for.
#[derive(Debug, Clone, Args)]
#[command(group(ArgGroup::new("list").required(true).multiple(true).args(["symbols", "group", "file", "holdings"])))]
pub struct CheckArgs {
    /// A `.toml` file with `kind = "rebalance"`.
    strategy: String,
    /// Symbols to choose from, comma separated.
    #[arg(long, value_delimiter = ',')]
    symbols: Vec<String>,
    /// Choose from this group in `stockwise.toml`. Can be given several times.
    #[arg(long, value_name = "NAME")]
    group: Vec<String>,
    /// Choose from the symbols in this text file: one on each line, or several with commas. Can be given
    /// several times; each list is screened on its own.
    #[arg(long, value_name = "LIST")]
    file: Vec<PathBuf>,
    /// Show which of your real holdings meet the conditions. This is never saved.
    #[arg(long, conflicts_with_all = ["symbols", "group", "file", "out"])]
    holdings: bool,
    /// Count the days to sell a position of this value. Default: an equal part of the starting cash of your
    /// paper account.
    #[arg(long, value_name = "MONEY")]
    amount: Option<Decimal>,
    /// Show every symbol, not only the chosen ones.
    #[arg(long)]
    all: bool,
    /// Write the chosen symbols to this file, for `--file`.
    #[arg(long, value_name = "LIST")]
    out: Option<PathBuf>,
    /// Do not save the screen.
    #[arg(long)]
    no_log: bool,
}

/// One list to choose from.
struct List {
    name: String,
    /// `None` for holdings, which are private and never saved.
    kind: Option<ListKind>,
    ids: Vec<InstrumentId>,
    file: Option<SymbolFile>,
}

/// One screen and what became of it.
struct Screened {
    screen: SavedScreen,
    /// `None` for holdings.
    kind: Option<ListKind>,
    /// The day of the screen it was compared with.
    since: Option<NaiveDate>,
    /// What became of it in the file of screens, or why it is not there.
    saved: Result<KeptAs, &'static str>,
}

/// Where the screens are saved.
pub(super) fn log_path() -> PathBuf {
    account::shared("screens.db")
}

/// Execute `stockwise screen …`.
pub(super) async fn execute(
    cfg: &WorkspaceConfig,
    action: &ScreenCommand,
    format: OutputFormat,
) -> Result<()> {
    match action {
        ScreenCommand::Check(args) => run_check(cfg, args, format).await,
        ScreenCommand::List { symbols, strategy } => {
            let choose = symbols::chooser(format);
            let ids = (symbols.iter())
                .map(|typed| Ok(symbols::settle_offline(typed, choose)?.0.canonical()))
                .collect::<Result<Vec<InstrumentId>>>()?;
            let hash = strategy
                .as_deref()
                .map(|name| Ok::<_, anyhow::Error>(rule(name)?.signal_settings().1));
            list::emit(&saved()?, &ids, hash.transpose()?.as_deref(), format)
        }
        ScreenCommand::Score(args) => score::run(cfg, args, format).await,
        ScreenCommand::Figures { action } => match action {
            FiguresCommand::Import { file, replace } => {
                let today = chrono::Local::now().date_naive();
                figures::import(file, *replace, today, format)
            }
            FiguresCommand::List => figures::list(format),
        },
    }
}

/// The saved screens, newest first.
pub(super) fn saved() -> Result<Vec<SavedScreen>> {
    let path = log_path();
    let read = || match ScreenLog::open_existing(&path)? {
        Some(log) => log.screens(),
        None => Ok(Vec::new()),
    };
    read().with_context(|| format!("failed to read the saved screens at {}", path.display()))
}

fn rule(strategy: &str) -> Result<TomlStrategySpec> {
    resolve_strategy_spec(strategy, Qty::new(DEFAULT_ORDER_QTY))
        .with_context(|| format!("failed to load strategy `{strategy}`"))
}

async fn run_check(cfg: &WorkspaceConfig, args: &CheckArgs, format: OutputFormat) -> Result<()> {
    if args.amount.is_some_and(|amount| amount <= Decimal::ZERO) {
        bail_invalid!("`--amount` must be more than zero");
    }
    if let Some(out) = &args.out {
        may_write(out)?;
    }
    let typed = symbols::settle(&args.symbols, symbols::chooser(format)).await?;
    let lists = lists(cfg, (&args.file, &args.group, args.holdings), &typed)?;
    let mut spec = rule(&args.strategy)?;
    check(&spec, &lists)?;
    if args.holdings {
        for_holdings(&mut spec);
    }
    if args.out.is_some() {
        one_table(tables(&lists))?;
    }
    let ids = lists.iter().flat_map(|list| &list.ids);
    let own = figures::Own::needed_by([&spec])?;
    figures::check(&spec, ids, cfg.sec_contact.as_deref(), &own)?;
    let vault = Vault::open(&paper::vault_dir())?;
    let feed = KeylessRouter::new()?;
    let log = (!args.holdings).then(log_path);
    let edgar = figures::edgar(cfg.sec_contact.as_deref())?;
    let about = About {
        holidays: &cfg.holidays,
        edgar: edgar.as_ref(),
        own: &own,
        cache: figures::cache(),
        amount: args.amount,
        cash: &cfg.starting_cash,
        log: log.as_deref(),
        save: !args.no_log,
    };
    let (screens, warnings) = screen(&feed, &vault, &spec, &lists, &about, &now_ns).await?;
    for warning in &warnings {
        eprintln!("warning: {warning}");
    }
    output::emit(&screens, &spec, args.all, format)?;
    if let Some(out) = &args.out {
        write_list(out, &screens)?;
    }
    let rows = screens.iter().flat_map(|one| &one.screen.rows);
    let silent = [Status::NoAnswer, Status::DoesNotApply];
    if rows.clone().all(|row| silent.contains(&row.status)) {
        bail!("no symbol has an answer");
    }
    Ok(())
}

/// How many tables `lists` give, one for each list and currency, as far as the currencies are known before the prices.
fn tables(lists: &[List]) -> usize {
    let of_list = |list: &List| {
        let known = list.ids.iter().filter_map(|id| id.quote_currency().ok());
        known.collect::<BTreeSet<Currency>>().len().max(1)
    };
    lists.iter().map(of_list).sum()
}

/// Fail when `--out` would have to write more than one list.
fn one_table(count: usize) -> Result<()> {
    if count != 1 {
        bail_invalid!(
            "`--out` writes the symbols of one list in one currency, and this command has {count}"
        );
    }
    Ok(())
}

/// Adjust `spec` for `--holdings`: drop ranking when conditions stand on their own, but keep a rank-only
/// basket whole so `check_screen` does not reject it as having nothing to choose by.
fn for_holdings(spec: &mut TomlStrategySpec) {
    let has_conditions =
        spec.hold_if.as_ref().is_some_and(|h| !h.is_empty()) || spec.min_turnover.is_some();
    if has_conditions {
        (spec.top, spec.keep, spec.rank_by, spec.score) = (None, None, None, None);
    }
}

/// The lists that were asked for, each with its name.
fn lists(
    cfg: &WorkspaceConfig,
    (files, groups, with_holdings): (&[PathBuf], &[String], bool),
    typed: &[String],
) -> Result<Vec<List>> {
    let mut lists = Vec::new();
    for path in files {
        let file = SymbolFile::read(path)?;
        lists.push(List {
            name: file.name().to_string(),
            kind: Some(ListKind::File),
            ids: file.ids(),
            file: Some(file),
        });
    }
    for name in groups {
        lists.push(List {
            name: name.clone(),
            kind: Some(ListKind::Group),
            ids: crate::cli::signals::group(cfg, name)?,
            file: None,
        });
    }
    if !typed.is_empty() {
        let ids = typed.iter().map(|raw| symbols::parse(raw));
        let ids = InstrumentId::one_per_listing(ids.collect::<Result<_>>()?);
        let names: Vec<&str> = ids.iter().map(InstrumentId::symbol).collect();
        lists.push(List {
            name: names.join(","),
            kind: Some(ListKind::Symbols),
            ids,
            file: None,
        });
    }
    if with_holdings {
        let held = holdings::imported_so_far(cfg)?.cfg;
        let held = crate::cli::portfolio::declared_positions(&held).into_iter();
        let held = held
            .filter(|p| p.net_qty() > Decimal::ZERO)
            .map(|p| p.instrument);
        lists.push(List {
            name: HOLDINGS.into(),
            kind: None,
            ids: held.collect(),
            file: None,
        });
    }
    for list in &mut lists {
        list.ids = InstrumentId::one_per_listing(std::mem::take(&mut list.ids));
        if list.ids.is_empty() {
            bail_invalid!("there are no symbols in {}", list.name);
        }
    }
    Ok(lists)
}

/// Check everything that needs no prices, so that a mistake costs no download.
fn check(spec: &TomlStrategySpec, lists: &[List]) -> Result<()> {
    let all: BTreeSet<&InstrumentId> = lists.iter().flat_map(|list| &list.ids).collect();
    if all.len() > MAX_SYMBOLS {
        bail_invalid!(
            "at most {MAX_SYMBOLS} symbols in one command; got {}",
            all.len()
        );
    }
    let mut names = BTreeSet::new();
    for list in lists {
        if !names.insert((list.kind, &list.name)) {
            // The saved screens of one would be taken for those of the other.
            bail_invalid!(
                "two lists are called `{}`; give them different names",
                list.name
            );
        }
        let mut by_currency: BTreeMap<Option<Currency>, Vec<InstrumentId>> = BTreeMap::new();
        for id in &list.ids {
            by_currency
                .entry(id.quote_currency().ok())
                .or_default()
                .push(id.clone());
        }
        for ids in by_currency.values() {
            check_screen(spec, ids)?;
        }
        one_meaning(spec, &list.name, by_currency.keys().flatten().copied())?;
    }
    Ok(())
}

/// Fail when an amount of money in a condition would mean something else for each of `currencies`.
fn one_meaning(
    spec: &TomlStrategySpec,
    list: &str,
    currencies: impl Iterator<Item = Currency>,
) -> Result<()> {
    let names: Vec<String> = currencies.map(|c| c.to_string()).collect();
    if let (true, Some(condition)) = (names.len() > 1, in_one_currency(spec)?) {
        bail_invalid!(
            "`{condition}` compares money with a plain number, and {list} has symbols in {}. Use a list for each \
             currency, a ratio such as `close / sma(200) > 1`, or `min_turnover`, which has an amount for each",
            names.join(" and ")
        );
    }
    Ok(())
}

/// The newest finished trading day of the exchange of `id`, when `last`, the day of its newest price, is before it. Also
/// whether the holidays of that year are known here: otherwise the day can have been one. `None` too where the hours are
/// not known.
fn day_without_price(
    id: &InstrumentId,
    last: Option<NaiveDate>,
    now_ns: i64,
    holidays: &ExtraDays,
) -> Option<(NaiveDate, bool)> {
    /// Free prices can be so late. A day that has just ended is not asked for.
    const SETTLED_NS: i64 = 30 * 60 * 1_000_000_000;
    let is_over = |day: NaiveDate| {
        let special = session_window_ns(id, day, holidays);
        let session = special.or_else(|| session_ns(id, i64::from(day.to_epoch_days())))?;
        // In India the official close takes as long by itself.
        let last = close_final_ns(id, session.start, session.end).max(session.end + SETTLED_NS);
        Some(last <= now_ns)
    };
    let today = exchange_date(id, now_ns);
    let days = today.iter_days().rev().take(14);
    let mut trading = days.filter(|day| is_trading_day(id, *day, holidays));
    let day = trading.find(|day| is_over(*day) == Some(true))?;
    if last.is_some_and(|last| last >= day) {
        return None;
    }
    let first = NaiveDate::from_ymd_opt(day.year(), 1, 1)?;
    let mut year = first
        .iter_days()
        .take_while(|other| other.year() == day.year());
    let known = year.any(|day| closed_holiday(id, day, &ExtraDays::default()).is_some());
    Some((day, known))
}

/// What a screen needs besides the rule and the lists.
struct About<'a> {
    /// Holidays that the user added.
    holidays: &'a ExtraDays,
    edgar: Option<&'a Edgar>,
    /// Company figures of the user.
    own: &'a Own,
    /// Where the SEC's answers are kept.
    cache: Option<PathBuf>,
    amount: Option<Decimal>,
    cash: &'a StartingCash,
    /// The file of screens, which also knows what was chosen before. `None` for holdings.
    log: Option<&'a Path>,
    /// Whether to save it there. Otherwise the file is only read, and not created.
    save: bool,
}

impl<'a> About<'a> {
    fn sources(&self, feed: &'a dyn MarketFeed, now_ns: i64) -> Sources<'a> {
        Sources {
            feed,
            edgar: self.edgar,
            own: self.own,
            cache: self.cache.clone(),
            now_ns,
        }
    }
}

/// Load the prices, choose from each list in each currency, and save the result. Also returns what the user has to
/// know about the symbols that the rule only looks at, and why something could not be saved.
async fn screen(
    feed: &dyn MarketFeed,
    vault: &Vault,
    spec: &TomlStrategySpec,
    lists: &[List],
    about: &About<'_>,
    clock: &(dyn Fn() -> i64 + Sync),
) -> Result<(Vec<Screened>, Vec<String>)> {
    let began_ns = clock();
    let ids: Vec<InstrumentId> = lists.iter().flat_map(|list| list.ids.clone()).collect();
    let ids = InstrumentId::one_per_listing(ids);
    let from_ns = (began_ns.div_euclid(DAY_NS) - LOOK_BACK_DAYS) * DAY_NS;
    // What the rule only looks at is loaded with the list, so that it has to be as new as the others.
    let looked_at = spec.reference_symbols()?;
    let all = ids.iter().chain(&looked_at).cloned().collect();
    let all = InstrumentId::one_per_listing(all);
    let bars = spec
        .warmup_bars()
        .max(spec.reference_warmup_bars())
        .max(LEAST_BARS);
    let mut shares = load(feed, vault, &all, bars, from_ns, began_ns)
        .await
        .shares;
    let (mut references, mut early, mut late) = (Vec::new(), Vec::new(), Vec::new());
    for id in &looked_at {
        match shares.iter().find(|(share, _)| share == id) {
            Some((_, Ok(share))) => {
                // The loader compares a symbol with others of its market, and here it can be the only one.
                let last = last_day(&share.id, &share.bars);
                match day_without_price(&share.id, last, began_ns, about.holidays) {
                    Some((day, true)) => bail!(
                        "the rules look at {}, and it has no current price: no price for {}",
                        short(&id.to_string()),
                        day_text(day)
                    ),
                    Some((day, false)) => late.push(format!(
                        "the rules look at {}, which has no price for {}. It is not known here whether that was a holiday, \
                         so the price before it was used",
                        short(&id.to_string()),
                        day_text(day)
                    )),
                    None => {}
                }
                if share.unofficial.is_some() {
                    early.push(short(&id.to_string()));
                }
                references.extend(share.bars.iter().cloned());
            }
            Some((_, Err(why))) => {
                bail!(
                    "the rules look at {}, and it has no current price: {why}",
                    short(&id.to_string())
                )
            }
            None => bail!(
                "the rules look at {}, which was not loaded",
                short(&id.to_string())
            ),
        }
    }
    shares.retain(|(id, _)| ids.contains(id));
    let spec = spec.clone().with_references(references);
    let mut warnings: Vec<String> = late;
    // Flag BSE listings with repeated circuit-locked sessions in the last 20 trading days.
    for (id, share) in &shares {
        let Ok(loaded) = share else { continue };
        if !stockwise_venues::symbols::is_bse_listing(&loaded.id) {
            continue;
        }
        const LIMIT_WINDOW: usize = 20;
        let (up, down) = stockwise_engine::price_limit::locked_days_in(&loaded.bars, LIMIT_WINDOW);
        let total = up + down;
        if total >= 2 {
            let checked = loaded.bars.len().saturating_sub(1).min(LIMIT_WINDOW);
            warnings.push(format!(
                "{} (BSE): locked at price limit on {total} of the last {checked} sessions ({up} up, {down} down); check circuit band and liquidity",
                short(&id.to_string())
            ));
        }
    }
    // When the prices of a whole market are late, the loader has nothing newer to compare them with.
    let mut perhaps = Vec::new();
    for (id, share) in &mut shares {
        let Ok(loaded) = share else { continue };
        let last = last_day(&loaded.id, &loaded.bars);
        match day_without_price(&loaded.id, last, began_ns, about.holidays) {
            Some((day, true)) => *share = Err(format!("no price for {}", day_text(day))),
            Some((_, false)) => perhaps.push(short(&id.to_string())),
            None => {}
        }
    }
    if !perhaps.is_empty() {
        let more = match perhaps.len() {
            0..=5 => String::new(),
            n => format!(" and {} more", n - 5),
        };
        perhaps.truncate(5);
        warnings.push(format!(
            "{}{more}: no price for the last weekday. It is not known here whether that was a holiday, so the price before \
             it was used",
            perhaps.join(", ")
        ));
    }
    let loaded = shares.iter().filter_map(|(_, share)| share.as_ref().ok());
    let loaded = loaded.map(|share| (&share.id, &share.bars[..], vault));
    let sources = about.sources(feed, began_ns);
    let (spec, _) = figures::load(spec, KIND, loaded, &sources).await?;
    if !early.is_empty() {
        warnings.push(format!(
            "the last close of {}, which the rules look at, is not official yet",
            early.join(", ")
        ));
    }
    let shares: BTreeMap<InstrumentId, Result<Loaded, String>> = shares.into_iter().collect();
    let made_at_ns = clock();
    let log = match about.log {
        Some(path) if about.save => ScreenLog::open(path).map(Some).unwrap_or_else(|e| {
            warnings.push(format!("the screens of today were not saved: {e}"));
            None
        }),
        Some(path) => ScreenLog::open_existing(path).unwrap_or_else(|e| {
            warnings.push(format!("the saved screens could not be read: {e}"));
            None
        }),
        None => None,
    };
    let mut done = Vec::new();
    for list in lists {
        for (currency, ids) in by_currency(list, &shares) {
            one_meaning(&spec, &list.name, by_currency(list, &shares).into_keys())?;
            // The price source has named the currencies by now.
            let named = |id: &InstrumentId| match shares.get(id) {
                Some(Ok(share)) => share.id.clone(),
                _ => id.clone(),
            };
            check_screen(&spec, &ids.iter().map(named).collect::<Vec<_>>())?;
            let mut one = empty(&spec, list, currency, &ids, &shares, made_at_ns);
            let names: Vec<InstrumentId> = ids.iter().map(InstrumentId::canonical).collect();
            let before = match &log {
                Some(log) => log.before(&one, &names)?,
                None => None,
            };
            fill(&mut one, &spec, list, &ids, &shares, before.as_ref(), about)?;
            if !early.is_empty() {
                // A saved screen never changes, so it has to say by itself that this close can.
                let early = early.join(", ");
                for row in one.rows.iter_mut().filter(|row| row.close.is_some()) {
                    row.official_close = Some(false);
                    row.why
                        .push_str(&format!("; the last close of {early} is not official yet"));
                }
            }
            let saved = match &log {
                // It would take the place of the real screen of that day, because the first one stays.
                Some(_) if about.save && one.rows.iter().all(|row| row.close.is_none()) => {
                    Err("there are no prices")
                }
                Some(_)
                    if about.save && one.rows.iter().all(|row| row.status == Status::NoAnswer) =>
                {
                    Err("no symbol has an answer")
                }
                Some(log) if about.save => log.add(&one).map_err(|e| {
                    warnings.push(format!("this screen was not saved: {e}"));
                    "it could not be written"
                }),
                _ if list.kind.is_none() => Err("holdings are never saved"),
                _ if about.save && about.log.is_some() => Err("it could not be written"),
                _ => Err("because of `--no-log`"),
            };
            done.push(Screened {
                screen: one,
                kind: list.kind,
                since: before.map(|before| before.day),
                saved,
            });
        }
    }
    Ok((done, warnings))
}

/// The symbols of `list` by their currency. One without prices whose currency nobody knows goes with the most.
fn by_currency(
    list: &List,
    shares: &BTreeMap<InstrumentId, Result<Loaded, String>>,
) -> BTreeMap<Currency, Vec<InstrumentId>> {
    let currency = |id: &InstrumentId| {
        let loaded = shares.get(id).and_then(|share| share.as_ref().ok());
        loaded.map_or(id, |share| &share.id).quote_currency().ok()
    };
    let mut counts: BTreeMap<Currency, usize> = BTreeMap::new();
    for known in list.ids.iter().filter_map(currency) {
        *counts.entry(known).or_default() += 1;
    }
    let most = counts.iter().max_by_key(|(_, count)| **count);
    let most = most.map_or(Currency::USD, |(currency, _)| *currency);
    let mut groups: BTreeMap<Currency, Vec<InstrumentId>> = BTreeMap::new();
    for id in &list.ids {
        groups
            .entry(currency(id).unwrap_or(most))
            .or_default()
            .push(id.clone());
    }
    groups
}

fn bars<'a>(
    shares: &'a BTreeMap<InstrumentId, Result<Loaded, String>>,
    id: &InstrumentId,
) -> &'a [Bar] {
    match shares.get(id) {
        Some(Ok(share)) => &share.bars,
        _ => &[],
    }
}

fn last_day(id: &InstrumentId, bars: &[Bar]) -> Option<NaiveDate> {
    Some(exchange_time::local_date(id, bars.last()?.open_ts_ns))
}

/// A screen of `ids` without its rows.
fn empty(
    spec: &TomlStrategySpec,
    list: &List,
    currency: Currency,
    ids: &[InstrumentId],
    shares: &BTreeMap<InstrumentId, Result<Loaded, String>>,
    made_at_ns: i64,
) -> SavedScreen {
    let (settings, settings_hash) = spec.signal_settings();
    let newest = ids
        .iter()
        .filter_map(|id| last_day(id, bars(shares, id)))
        .max();
    SavedScreen {
        format: SCREEN_FORMAT,
        day: newest
            .unwrap_or_else(|| chrono::DateTime::from_timestamp_nanos(made_at_ns).date_naive()),
        made_at_ns,
        list: list.name.clone(),
        list_kind: list.kind.unwrap_or(ListKind::Symbols),
        currency,
        strategy: spec.name.clone(),
        settings,
        settings_hash,
        version: env!("CARGO_PKG_VERSION").into(),
        amount: None,
        top: spec.top,
        keep: spec.keep,
        rows: Vec::new(),
    }
}

/// Judge `ids` and put a row for each into `screen`, the chosen ones first.
fn fill(
    screen: &mut SavedScreen,
    spec: &TomlStrategySpec,
    list: &List,
    ids: &[InstrumentId],
    shares: &BTreeMap<InstrumentId, Result<Loaded, String>>,
    before: Option<&SavedScreen>,
    about: &About<'_>,
) -> Result<()> {
    let names: Vec<InstrumentId> = ids.iter().map(InstrumentId::canonical).collect();
    let pairs: Vec<(&InstrumentId, &[Bar])> = names
        .iter()
        .zip(ids)
        .map(|(name, id)| (name, bars(shares, id)))
        .collect();
    let held = before.map(SavedScreen::held).unwrap_or_default();
    let judged = judge(spec, &pairs, &held)?;
    let chosen = judged.iter().filter(|one| one.status.is_held()).count();
    let parts = Decimal::from(spec.top.unwrap_or(chosen).max(1));
    let amount = about
        .amount
        .unwrap_or_else(|| (about.cash.of(screen.currency).amount / parts).round_dp(2));
    screen.amount = Some(amount);
    for ((name, id), one) in names.iter().zip(ids).zip(&judged) {
        let loaded = shares.get(id);
        let bars = bars(shares, id);
        let why = match loaded {
            Some(Ok(share)) => why(spec, one, share),
            Some(Err(reason)) => {
                let place = list.file.as_ref().and_then(|f| f.line_in(&id.to_string()));
                place.map_or_else(|| reason.clone(), |line| format!("{line}: {reason}"))
            }
            None => "it was not loaded".into(),
        };
        screen.rows.push(SavedRow {
            symbol: name.clone(),
            kind: kind(id).into(),
            status: one.status,
            place: one.place,
            rank: one.rank,
            why,
            day: last_day(id, bars),
            close: bars.last().map(|bar| bar.close.as_decimal()),
            official_close: loaded
                .and_then(|share| share.as_ref().ok())
                .map(|share| share.unofficial.is_none()),
            days_to_sell: usual_turnover(bars).and_then(|usual| days_to_sell(amount, usual)),
            source: route_venue(id).into(),
            change: None,
            figures: sourced(spec, name, bars),
            parts: saved_parts(one),
            extension_atr: extension(bars),
        });
    }
    let order = |row: &SavedRow| (row.place.is_none(), row.place, row.status);
    screen.rows.sort_by_key(order);
    if let Some(before) = before {
        screen.compare(before);
    }
    Ok(())
}

/// The company figures that the rule looks at, with their sources.
fn sourced(spec: &TomlStrategySpec, name: &InstrumentId, bars: &[Bar]) -> Vec<SavedFigure> {
    let (Some(known), Some(bar), Ok(names)) = (&spec.figures, bars.last(), spec.figure_names())
    else {
        return Vec::new();
    };
    let one = |figure: &str| {
        let (value, origin) = known.sourced(name, figure, bar)?;
        Some(SavedFigure {
            name: figure.into(),
            value,
            origin: origin.clone(),
        })
    };
    names.into_iter().filter_map(one).collect()
}

/// The places of `one` in the parts of its score.
fn saved_parts(one: &Judged) -> Vec<SavedPart> {
    let part = |(name, place): &(String, f64)| SavedPart {
        name: name.clone(),
        place: *place,
    };
    one.parts.iter().map(part).collect()
}

fn kind(id: &InstrumentId) -> &'static str {
    if id.is_crypto_pair() {
        "coin"
    } else if id.symbol().starts_with('^') {
        "index"
    } else {
        "listed"
    }
}

/// A number with as many digits as a reader needs.
fn number(value: f64) -> String {
    let digits = match value.abs() {
        v if v >= 1000.0 => 0,
        v if v >= 1.0 => 2,
        _ => 4,
    };
    // Adding zero turns -0.0 into 0.0.
    let text = format!("{:.digits$}", value + 0.0);
    match text.split_once('.') {
        Some(_) => text.trim_end_matches('0').trim_end_matches('.').to_string(),
        None => text,
    }
}

/// Why `one` has its status, in words.
fn reason(spec: &TomlStrategySpec, one: &Judged, id: &InstrumentId) -> String {
    let conditions = one
        .checks
        .iter()
        .filter(|check| !["rank_by", "score"].contains(&check.text.as_str()))
        .count();
    let passed = match conditions {
        0 => "has a place".to_string(),
        1 => "passed the condition".into(),
        2 => "passed both conditions".into(),
        n => format!("passed all {n} conditions"),
    };
    match one.status {
        Status::Chosen => passed,
        Status::Stays => {
            let keep = spec.keep.unwrap_or_default();
            format!("chosen before, and not below place {keep}")
        }
        Status::NoRoom => {
            let top = spec.top.unwrap_or_default();
            format!("{passed}, but there is room for {top} only")
        }
        Status::Out => {
            let failed = one.against().map(|check| {
                let seen = check
                    .seen
                    .iter()
                    .filter_map(|(name, value)| Some(format!("{name} {}", number((*value)?))));
                let seen: Vec<String> = seen.collect();
                format!("`{}` does not hold ({})", check.text, seen.join(", "))
            });
            failed.collect::<Vec<_>>().join("; ")
        }
        Status::DoesNotApply => {
            let what: Vec<String> = one
                .against()
                .map(|check| format!("`{}`", check.text))
                .collect();
            format!("does not apply to it: {}", what.join(", "))
        }
        Status::NoAnswer | Status::NotKnown => {
            let mut missing = Vec::new();
            for check in one.against() {
                let unknown = check.seen.iter().filter(|(_, value)| value.is_none());
                let unknown: Vec<&String> = unknown.map(|(name, _)| name).collect();
                let unknown = if unknown.is_empty() {
                    vec![&check.text]
                } else {
                    unknown
                };
                missing.extend(unknown.into_iter().map(|name| format!("`{name}`")));
            }
            missing.sort();
            missing.dedup();
            let text = format!("not known: {}", missing.join(", "));
            let known = spec.figures.as_ref();
            match known.and_then(|figures| figures.unknown(id)) {
                Some(why) => format!("{text} ({why})"),
                None => text,
            }
        }
    }
}

/// [`reason`], and what else there is to know of the last day.
fn why(spec: &TomlStrategySpec, one: &Judged, share: &Loaded) -> String {
    let mut text = reason(spec, one, &share.id);
    let filed = sourced(spec, &share.id, &share.bars)
        .into_iter()
        .map(|one| one.origin);
    if let Some(newest) = filed.max_by_key(|origin| origin.published) {
        text.push_str(&format!(
            "; figures: {} of {}",
            newest.source,
            day_text(newest.published)
        ));
    }
    let side = match locked(&share.bars) {
        LimitDay::Up => Some(("upper", "buy")),
        LimitDay::Down => Some(("lower", "sell")),
        LimitDay::Free | LimitDay::Unsure => None,
    };
    if let (Some((limit, side)), Some(day)) = (side, last_day(&share.id, &share.bars)) {
        text.push_str(&format!(
            "; locked at its {limit} price limit on {}, when nobody could {side}",
            day_text(day)
        ));
    }
    if share.unofficial.is_some() {
        text.push_str("; its last close is not official yet");
    }
    text
}

/// Fail when `path` is a file that is not from `--out`.
fn may_write(path: &Path) -> Result<()> {
    match std::fs::read_to_string(path) {
        Ok(text) if text.starts_with(CHOSEN_ON) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        _ => not_from_here(path),
    }
}

fn not_from_here<T>(path: &Path) -> Result<T> {
    bail_invalid!(
        "`{}` is there already and is not from `--out`, so it is left alone; choose another name",
        path.display()
    )
}

/// Write `text` to `path`. The prices took a while, so somebody can have put another file there since [`may_write`].
fn put(path: &Path, text: &str) -> Result<()> {
    let cannot = || format!("cannot write `{}`", path.display());
    let mut options = OpenOptions::new();
    let mut file = match options.write(true).create_new(true).open(path) {
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            let old = OpenOptions::new().read(true).write(true).open(path);
            let mut old = old.with_context(cannot)?;
            let mut before = String::new();
            // The file that was looked at is the one that is emptied.
            if old.read_to_string(&mut before).is_err() || !before.starts_with(CHOSEN_ON) {
                return not_from_here(path);
            }
            old.set_len(0).with_context(cannot)?;
            old.rewind().with_context(cannot)?;
            old
        }
        new => new.with_context(cannot)?,
    };
    file.write_all(text.as_bytes()).with_context(cannot)
}

/// Write the chosen symbols to `path`, with the day on which they were chosen.
fn write_list(path: &Path, screens: &[Screened]) -> Result<()> {
    let [one] = screens else {
        return one_table(screens.len());
    };
    let held: Vec<String> = (one.screen.rows.iter())
        .filter(|row| row.status.is_held())
        .map(|row| row.symbol.to_string())
        .collect();
    if held.is_empty() {
        bail!(
            "no symbol was chosen, so `{}` was not written",
            path.display()
        );
    }
    let clean = |text: &str| text.replace(char::is_control, " ");
    let text = format!(
        "{CHOSEN_ON}{}\n# {} chose {} of {} from {}.\n# A backtest that begins before that day looks good because of \
         how they were chosen.\n{}\n",
        one.screen.day,
        clean(&one.screen.strategy),
        held.len(),
        one.screen.rows.len(),
        clean(&one.screen.list),
        held.join("\n")
    );
    put(path, &text)
}

#[cfg(test)]
mod tests;
