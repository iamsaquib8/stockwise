//! `stockwise holdings`: the user's real shares, read from the file a broker lets people download.
//!
//! They are kept in the user's settings folder, one file for each broker, and join the typed
//! `[[lots]]` wherever holdings are shown. No broker is contacted and no order can be sent.

mod decrypt;
mod groww;
mod income;
pub(super) mod isin;
mod own;
mod rebalance;
pub(super) mod risk;
mod splits;
mod table;
#[cfg(feature = "personal")]
pub(super) mod tax;
pub(super) mod trades;
mod zerodha;

#[cfg(test)]
pub(super) use splits::ImportDay;
pub(super) use splits::{Shown, imported, imported_for_ai, imported_so_far};

use super::config::{ConfigLot, WorkspaceConfig};
use super::error::bail_invalid;
use super::{OutputFormat, csv_escape, run_days};
use anyhow::{Context, Result};
use chrono::NaiveDate;
use clap::{Subcommand, ValueEnum};
use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use stockwise_engine::PriceList;
use stockwise_types::{InstrumentId, Price, Qty, private_fs};
use stockwise_venues::YahooFeed;
pub(super) use table::Row as FileRow;

/// The symbol of each ISIN that was matched.
const SYMBOLS: &str = "symbols.json";

/// Version of the saved files.
const FORMAT: u32 = 1;

/// A broker whose files can be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Broker {
    Groww,
    Zerodha,
    Csv,
}

impl Broker {
    const fn id(self) -> &'static str {
        match self {
            Self::Groww => "groww",
            Self::Zerodha => "zerodha",
            Self::Csv => "csv",
        }
    }

    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Groww => "Groww",
            Self::Zerodha => "Zerodha",
            Self::Csv => "CSV",
        }
    }

    /// Whose charges the trades of its file paid, or `None` when the file is broker-neutral.
    pub(super) const fn price_list(self) -> Option<PriceList> {
        match self {
            Self::Groww => Some(PriceList::Groww),
            Self::Zerodha => Some(PriceList::Zerodha),
            Self::Csv => None,
        }
    }
}

/// Where to obtain the password for an encrypted `.xlsx` broker file.
///
/// Raw `--password <plain>` CLI flags are intentionally not offered so secrets never leak via
/// shell history or process listings.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct PasswordArgs {
    /// Read the password for an encrypted file from stdin (one line).
    #[arg(long, conflicts_with = "password_keyring")]
    pub password_stdin: bool,
    /// Read the password for an encrypted file from the OS keyring under this profile name.
    #[arg(long, value_name = "PROFILE", conflicts_with = "password_stdin")]
    pub password_keyring: Option<String>,
}

/// Holdings subcommands.
#[derive(Debug, Clone, Subcommand)]
pub enum HoldingsCommand {
    /// Read your shares from the holdings file of your broker, `.xlsx` or CSV.
    ///
    /// Shows what the file holds and saves only after you agree. Password-protected `.xlsx` files
    /// are decrypted in memory. The file names shares by ISIN; each ISIN is sent to Yahoo's search
    /// once to find its symbol, and nothing else is.
    #[command(after_help = "Example: stockwise holdings import holdings.xlsx --broker groww")]
    Import {
        /// The file you downloaded.
        file: PathBuf,
        /// Broker the file is from.
        #[arg(long, value_enum)]
        broker: Broker,
        /// Symbol of a share that was left out, such as `INE021A01026=ASIANPAINT.NS`. Repeatable.
        #[arg(long = "match", value_name = "ISIN=SYMBOL", value_parser = isin::parse_match)]
        matches: Vec<(String, String)>,
        /// Save without asking.
        #[arg(long)]
        yes: bool,
        #[command(flatten)]
        password: PasswordArgs,
    },
    /// Read your dated buys and sells from the order history or tradebook of your broker, `.xlsx` or CSV.
    ///
    /// Shows a summary and saves only after you agree. Password-protected `.xlsx` files are
    /// decrypted in memory. A trade that is saved already is not added again. With imported
    /// holdings it also names every share whose number does not follow from the trades.
    #[command(after_help = "Example: stockwise holdings trades orders.xlsx --broker groww")]
    Trades {
        /// The file you downloaded.
        file: PathBuf,
        /// Broker the file is from.
        #[arg(long, value_enum)]
        broker: Broker,
        /// Save without asking.
        #[arg(long)]
        yes: bool,
        #[command(flatten)]
        password: PasswordArgs,
    },
    /// Show what your imported trades earned after charges, next to the same money in a Nifty 50 fund.
    ///
    /// It also lists the dividends you received. It is a record of the past and gives no advice.
    #[command(after_help = "Example: stockwise holdings returns --from 2026-04-01 --to 2026-12-31")]
    Returns {
        /// First day to count (`YYYY-MM-DD`). Shares held then start at the previous close.
        #[arg(long)]
        from: Option<String>,
        /// Last day to count (`YYYY-MM-DD`). Default: the last day with a closing price.
        #[arg(long)]
        to: Option<String>,
        /// The value on each day too, with `--json` or `--csv`.
        #[arg(long)]
        daily: bool,
    },
    /// Show which whole shares would bring your imported shares to weights that you choose, and the charges.
    ///
    /// A preview only: it places, prepares and saves no order and changes no file. The weights are yours, and it
    /// gives no advice.
    #[command(after_help = "Example: stockwise holdings rebalance --max-weight 20%")]
    Rebalance(rebalance::RebalanceArgs),
    /// Check concentration cap breaches, sector exposure, and rolling beta/correlation against benchmark indices.
    ///
    /// Uses local vault daily bars and sector overrides (`[sectors]` in stockwise.toml or `holdings/sectors.csv`);
    /// never mixes currencies silently. Educational output, not financial advice.
    #[command(after_help = "Example: stockwise holdings risk --max-single 20 --max-sector 35")]
    Risk(risk::RiskArgs),
    /// Experimental personal tax-lot & STCL/LTCG harvest awareness (educational math only, not tax advice).
    #[cfg(feature = "personal")]
    #[command(after_help = "Example: stockwise holdings tax --fy 2026-27")]
    Tax(tax::TaxArgs),
    /// Show trailing 12-month dividends, yield-on-cost, current yield, and upcoming ex-dividend dates.
    ///
    /// Uses your imported holdings and typed `[[lots]]`, separated by currency.
    #[command(after_help = "Example: stockwise holdings income --overrides distributions.toml")]
    Income {
        /// Optional CSV or TOML file with distribution overrides (e.g. Indian REIT/InvIT payouts split into dividend, interest, and capital return).
        #[arg(long, value_name = "FILE")]
        overrides: Option<PathBuf>,
        /// Reference date (`YYYY-MM-DD`) for the trailing 12-month window. Default: today (UTC).
        #[arg(long, value_name = "DATE")]
        as_of: Option<String>,
        /// Days ahead to look for upcoming ex-dividend dates.
        #[arg(long, default_value_t = 90)]
        days_ahead: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Holding {
    isin: String,
    symbol: String,
    name: String,
    quantity: Decimal,
    average_price: Decimal,
}

/// A share the user holds that no total can count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct LeftOut {
    isin: String,
    name: String,
    quantity: Decimal,
    reason: String,
}

/// The shares at one broker on one day, as saved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Snapshot {
    format: u32,
    broker: Broker,
    as_of: Option<NaiveDate>,
    holdings: Vec<Holding>,
    left_out: Vec<LeftOut>,
}

/// Where imports are kept: in the settings folder of the user, never in the current one.
pub(super) fn folder() -> Result<PathBuf> {
    // A test must never see the holdings of the person who runs it.
    #[cfg(test)]
    return Ok(super::account::shared("holdings"));
    #[cfg(not(test))]
    stockwise_types::folders::settings_dir()
        .map(|dir| dir.join("holdings"))
        .context("cannot find your settings folder")
}

fn snapshot_path(folder: &Path, broker: Broker) -> PathBuf {
    folder.join(format!("{}.json", broker.id()))
}

/// The lines of a CSV file, or of the only sheet of an `.xlsx`, for other files than those of a broker.
pub(super) fn file_rows(path: &Path) -> Result<Vec<FileRow>> {
    match only_table(table::read(path)?) {
        Some(rows) => Ok(rows),
        None => bail_invalid!("`{}` has more than one sheet with data", path.display()),
    }
}

/// The one table with any text, or an empty one. `None` when there are several. A sheet can have cells without text, such
/// as coloured ones.
fn only_table(mut tables: Vec<Vec<FileRow>>) -> Option<Vec<FileRow>> {
    let has_text = |row: &FileRow| row.cells.iter().any(|cell| !cell.trim().is_empty());
    tables.retain(|rows| rows.iter().any(has_text));
    (tables.len() < 2).then(|| tables.pop().unwrap_or_default())
}

/// `None` when there is no such file.
fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match std::fs::read(path) {
        Ok(body) => serde_json::from_slice(&body).map(Some).with_context(|| {
            format!(
                "cannot read `{}`; delete it and import your file again",
                path.display()
            )
        }),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("cannot read `{}`", path.display())),
    }
}

/// Readable only by the user, and never half written.
fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let body = serde_json::to_vec_pretty(value)?;
    let new = path.with_extension(format!("{}.tmp", std::process::id()));
    path.parent()
        .map_or(Ok(()), private_fs::create_dir_all)
        .and_then(|()| private_fs::write(&new, &body))
        .and_then(|()| std::fs::rename(&new, path))
        .with_context(|| format!("cannot save `{}`", path.display()))
}

/// Do `work`, which reads a file here and writes it again, while no other import does the same. Otherwise the
/// one that writes last would throw away what the other has just saved.
fn alone<T>(folder: &Path, work: impl FnOnce() -> Result<T>) -> Result<T> {
    let path = folder.join("import.lock");
    let _lock = private_fs::create_dir_all(folder)
        .and_then(|()| run_days::open_lock(&path))
        .and_then(|file| file.lock().map(|()| file))
        .with_context(|| format!("cannot lock `{}`", path.display()))?;
    work()
}

fn load(folder: &Path, broker: Broker) -> Result<Option<Snapshot>> {
    let path = snapshot_path(folder, broker);
    let snapshot: Option<Snapshot> = read_json(&path)?;
    if snapshot.as_ref().is_some_and(|s| s.format > FORMAT) {
        bail_invalid!(
            "`{}` was saved by a newer StockWise; update this one",
            path.display()
        );
    }
    Ok(snapshot)
}

/// The symbol `id` as imports save it, or `None` for one that is not from India.
fn indian(id: &InstrumentId) -> Option<String> {
    let symbol = id.canonical().symbol().to_string();
    (symbol.ends_with(".NS") || symbol.ends_with(".BO")).then_some(symbol)
}

/// The imports of one broker.
struct Imported {
    broker: Broker,
    snapshot: Option<Snapshot>,
    trades: Vec<trades::Trade>,
}

fn all_imported(folder: &Path) -> Result<Vec<Imported>> {
    let brokers = Broker::value_variants().iter();
    brokers
        .map(|&broker| {
            Ok(Imported {
                broker,
                snapshot: load(folder, broker)?,
                trades: trades::saved(folder, broker)?,
            })
        })
        .collect()
}

/// Distinct canonical symbols across all saved broker snapshots. Strictly read-only: never calls
/// Yahoo and never touches `holding-splits.json`.
pub(super) fn saved_symbols() -> Result<Vec<String>> {
    let dir = folder()?;
    let mut symbols = Vec::new();
    for &broker in Broker::value_variants() {
        if let Some(snapshot) = load(&dir, broker)? {
            for h in snapshot.holdings {
                let sym = h.symbol.trim();
                if !sym.is_empty() && !symbols.iter().any(|s| s == sym) {
                    symbols.push(sym.to_string());
                }
            }
        }
    }
    Ok(symbols)
}

/// What imports have under `old`, a line for each broker that has any.
pub(super) fn booked(folder: &Path, old: &InstrumentId, new: &InstrumentId) -> Result<Vec<String>> {
    let (Some(old), Some(new)) = (indian(old), indian(new)) else {
        return Ok(Vec::new());
    };
    let mut lines = Vec::new();
    for one in all_imported(folder)? {
        let shares = || one.snapshot.iter().flat_map(|s| &s.holdings);
        let held: Vec<_> = shares().filter(|h| h.symbol == old).collect();
        let trades = one.trades.iter().filter(|t| t.symbol == old).count();
        if held.is_empty() && trades == 0 {
            continue;
        }
        let quantity: Decimal = held.iter().map(|h| h.quantity).sum();
        let mut line = format!(
            "imported from {}: {} held, {trades} trade(s)",
            one.broker.name(),
            quantity.normalize()
        );
        // The file of the broker is the truth here, and comes anew with each import.
        if shares().any(|h| h.symbol == new) || one.trades.iter().any(|t| t.symbol == new) {
            line += &format!("; added to what is there under {new}");
        }
        lines.push(line);
    }
    Ok(lines)
}

/// Give the imported shares and trades of `old` the symbol `new`, and use it for later imports too. After a
/// failure it can be done again.
pub(super) fn rename(folder: &Path, old: &InstrumentId, new: &InstrumentId) -> Result<()> {
    let (Some(old), Some(new)) = (indian(old), indian(new)) else {
        return Ok(());
    };
    if !folder.exists() {
        return Ok(());
    }
    alone(folder, || {
        let mut all = all_imported(folder)?;
        let mut has_any = false;
        let mut chosen = Vec::new();
        for one in &all {
            let shares = one.snapshot.iter().flat_map(|s| &s.holdings);
            let shares = shares.map(|h| (&h.symbol, &h.isin));
            let trades = one.trades.iter().map(|t| (&t.symbol, &t.isin));
            for (_, isin) in shares.chain(trades).filter(|(symbol, _)| **symbol == old) {
                has_any = true;
                if !isin.is_empty() {
                    chosen.push((isin.clone(), new.clone()));
                }
            }
        }
        if !has_any {
            return Ok(());
        }
        // First, because without a share under the old symbol nobody would come back for it.
        if !chosen.is_empty() {
            isin::add(&folder.join(SYMBOLS), &chosen, Vec::new())?;
        }
        for one in &mut all {
            let shares = one.snapshot.iter_mut().flat_map(|s| &mut s.holdings);
            let mut shares: Vec<_> = shares.filter(|h| h.symbol == old).collect();
            shares.iter_mut().for_each(|h| h.symbol.clone_from(&new));
            if !shares.is_empty() {
                write_json(&snapshot_path(folder, one.broker), &one.snapshot)?;
            }
            let trades = one.trades.iter_mut();
            let mut trades: Vec<_> = trades.filter(|t| t.symbol == old).collect();
            trades.iter_mut().for_each(|t| t.symbol.clone_from(&new));
            if !trades.is_empty() {
                trades::save(folder, one.broker, &one.trades)?;
            }
        }
        Ok(())
    })
}

/// The imported trades of each broker that has any, oldest first.
pub(super) fn saved_trades(folder: &Path) -> Result<Vec<(Broker, Vec<trades::Trade>)>> {
    let mut all = Vec::new();
    let known = read_json(&folder.join(SYMBOLS))?.unwrap_or_default();
    for &broker in Broker::value_variants() {
        let mut trades = trades::saved(folder, broker)?;
        // The holdings can have been imported after them.
        trades::name_shares(&mut trades, &known);
        if !trades.is_empty() {
            all.push((broker, trades));
        }
    }
    Ok(all)
}

/// The imported trades of every broker for the chart of the desk, as they were made.
pub(super) fn chart_trades(folder: &Path) -> Result<Vec<stockwise_tui::ChartTrade>> {
    let mut all = Vec::new();
    for (broker, trades) in saved_trades(folder)? {
        for trade in trades {
            all.push(trades::for_chart(&trade).with_context(|| {
                format!("`{}` is damaged", trades::path(folder, broker).display())
            })?);
        }
    }
    Ok(all)
}

/// Every share whose number does not follow from `trades`; `None` without imported holdings of `broker`.
pub(super) fn differences(
    folder: &Path,
    broker: Broker,
    trades: &[trades::Trade],
    splits: &trades::Splits,
    today: NaiveDate,
) -> Result<Option<Vec<trades::Difference>>> {
    let holdings = load(folder, broker)?;
    Ok(holdings.map(|h| trades::compare(trades, splits, &h, today)))
}

fn note(s: &Snapshot) -> String {
    let mut note = format!("your {} holdings are {}", s.broker.name(), day(s.as_of));
    if !s.left_out.is_empty() {
        let names: Vec<&str> = s.left_out.iter().map(|l| l.name.as_str()).collect();
        note += &format!("; left out: {}", names.join(", "));
    }
    note
}

fn lot(held: &Holding) -> Result<ConfigLot> {
    Ok(ConfigLot {
        symbol: held.symbol.parse()?,
        qty: Qty::new(held.quantity),
        unit_cost: Price::try_new(held.average_price)?,
        fee: Decimal::ZERO,
    })
}

fn day(as_of: Option<NaiveDate>) -> String {
    as_of.map_or_else(
        || "from a file without a date".into(),
        |d| format!("as of {d}"),
    )
}

/// What an import would save, next to what is there.
#[derive(Debug)]
struct Found {
    new: Snapshot,
    old: Option<Snapshot>,
    /// Shares that are also typed under `[[lots]]`.
    typed: Vec<String>,
    /// What to know about the file.
    notes: Vec<String>,
}

impl Found {
    fn changed(&self) -> bool {
        self.old.as_ref() != Some(&self.new)
    }
}

async fn look(
    feed: &YahooFeed,
    folder: &Path,
    cfg: &WorkspaceConfig,
    broker: Broker,
    file: &Path,
    matches: &[(String, String)],
    password: &PasswordArgs,
) -> Result<Found> {
    let tables = table::read_with_password(file, password)?;
    let read = match broker {
        Broker::Groww => groww::holdings(&tables),
        Broker::Zerodha => zerodha::holdings(&tables),
        Broker::Csv => own::holdings(&tables),
    };
    let read = match read {
        Ok(read) => read,
        Err(why) => bail_invalid!("cannot use `{}`: {why}", file.display()),
    };
    let today = trades::india(chrono::Utc::now().timestamp_nanos_opt().unwrap_or(i64::MAX));
    if let Some(day) = read.as_of.filter(|day| *day > today) {
        bail_invalid!(
            "cannot use `{}`: it says that it is from {day}, which is in the future",
            file.display()
        );
    }
    let old = load(folder, broker)?;
    if let Some(saved) = old.as_ref().and_then(|s| s.as_of)
        && read.as_of.is_none_or(|new| new < saved)
    {
        let this = match read.as_of {
            Some(new) => format!("is from {new}"),
            None => "has no date that StockWise can read".into(),
        };
        bail_invalid!(
            "this file {this}, but the saved holdings are from {saved}; download a new file. \
             To use this one all the same, delete `{}` first",
            snapshot_path(folder, broker).display()
        );
    }
    if let Some((isin, _)) = matches
        .iter()
        .find(|(isin, _)| read.held.iter().all(|h| h.isin != *isin))
    {
        bail_invalid!("`--match {isin}=...`: this ISIN is not in the file");
    }
    fn qualified(h: &groww::Held) -> Option<&str> {
        h.symbol
            .as_deref()
            .filter(|s| s.ends_with(".NS") || s.ends_with(".BO"))
    }
    let chosen = |isin: &str| matches.iter().any(|(given, _)| given == isin);
    // The symbol that is known for an ISIN goes before that of the file: the share can have a new one since.
    let known: BTreeMap<String, String> = read_json(&folder.join(SYMBOLS))?.unwrap_or_default();
    // Without a cost there is no gain to show, so its symbol is not asked for. A share that
    // already carries `.NS` or `.BO` needs no lookup unless `--match` overrides it.
    let shares: Vec<isin::Share<'_>> = read
        .held
        .iter()
        .filter(|h| h.average_price.is_some() && h.unsure.is_none())
        .filter(|h| qualified(h).is_none() || chosen(&h.isin) || known.contains_key(&h.isin))
        .map(|h| isin::Share {
            isin: &h.isin,
            name: &h.name,
            symbol: h.symbol.as_deref(),
        })
        .collect();
    let symbols = isin::resolve(feed, &folder.join(SYMBOLS), &shares, matches).await?;
    let mut new = Snapshot {
        format: FORMAT,
        broker,
        as_of: read.as_of,
        holdings: Vec::new(),
        left_out: Vec::new(),
    };
    for held in read.held {
        let symbol = symbols
            .get(&held.isin)
            .filter(|_| !held.isin.is_empty())
            .cloned()
            .or_else(|| qualified(&held).map(|s| Ok(s.to_string())));
        match (held.average_price, symbol) {
            (Some(average_price), Some(Ok(symbol))) => new.holdings.push(Holding {
                isin: held.isin,
                symbol,
                name: held.name,
                quantity: held.quantity,
                average_price,
            }),
            (_, symbol) => new.left_out.push(LeftOut {
                isin: held.isin,
                name: held.name,
                quantity: held.quantity,
                reason: held
                    .unsure
                    .or_else(|| symbol.and_then(Result::err))
                    .unwrap_or_else(|| "the file has no average buy price".into()),
            }),
        }
    }
    let typed = |held: &&Holding| {
        let id = held.symbol.parse::<InstrumentId>().ok();
        cfg.lots.iter().any(|lot| Some(&lot.symbol) == id.as_ref())
    };
    let typed = new.holdings.iter().filter(typed).map(|h| h.symbol.clone());
    Ok(Found {
        typed: typed.collect(),
        notes: read.notes,
        new,
        old,
    })
}

fn preview(found: &Found) -> String {
    let new = &found.new;
    let mut out = format!(
        "{} holdings {}\n{:<14} {:>12} {:>14} {:>16}  NAME",
        new.broker.name(),
        day(new.as_of),
        "SYMBOL",
        "QTY",
        "AVG PRICE",
        "COST"
    );
    let mut total = Some(Decimal::ZERO);
    for h in &new.holdings {
        let cost = h.quantity.checked_mul(h.average_price);
        total = total
            .zip(cost)
            .and_then(|(sum, cost)| sum.checked_add(cost));
        out += &format!(
            "\n{:<14} {:>12} {:>14} {:>16}  {}",
            h.symbol,
            h.quantity.to_string(),
            h.average_price.to_string(),
            cost.map_or_else(|| "n/a".into(), |c| format!("{:.2}", c.round_dp(2))),
            h.name
        );
    }
    if let Some(total) = total {
        out += &format!(
            "\n{} shares, bought for {:.2} INR before charges",
            new.holdings.len(),
            total.round_dp(2)
        );
    }
    for note in &found.notes {
        out += &format!("\n{note}");
    }
    for l in &new.left_out {
        out += &format!(
            "\nLeft out: {} of {} ({}): {}",
            l.quantity, l.name, l.isin, l.reason
        );
    }
    if let Some(l) = new.left_out.iter().find(|l| l.reason.starts_with("Yahoo")) {
        out += &format!(
            "\nIf you know the symbol of one, add `--match {}=` and the symbol, such as `ASIANPAINT.NS`.",
            l.isin
        );
    }
    if !found.typed.is_empty() {
        out += &format!(
            "\nAlso typed under [[lots]]: {}. Both are counted, so remove the typed ones if they are \
             the same shares.",
            found.typed.join(", ")
        );
    }
    if let Some(old) = found.old.as_ref().filter(|_| found.changed()) {
        out += &format!(
            "\nThis replaces {} saved shares {}.",
            old.holdings.len() + old.left_out.len(),
            day(old.as_of)
        );
    }
    out
}

fn preview_csv(new: &Snapshot) -> String {
    let mut out = String::from("isin,symbol,name,quantity,average_price,left_out");
    let mut push = |cells: [&str; 6]| {
        out.push('\n');
        out += &cells.map(csv_escape).join(",");
    };
    for h in &new.holdings {
        let (quantity, price) = (h.quantity.to_string(), h.average_price.to_string());
        push([&h.isin, &h.symbol, &h.name, &quantity, &price, ""]);
    }
    for l in &new.left_out {
        push([&l.isin, "", &l.name, &l.quantity.to_string(), "", &l.reason]);
    }
    out
}

/// Whether to save: `--yes`, or a yes on the terminal. Anything else means no.
pub(super) fn agreed(format: OutputFormat, yes: bool, question: &str) -> Result<bool> {
    let ask = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if yes || format != OutputFormat::Human || !ask {
        return Ok(yes);
    }
    print!("{question} [y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    let answer = answer.trim().to_ascii_lowercase();
    Ok(matches!(answer.as_str(), "y" | "yes"))
}

/// How it ended.
fn outcome(changed: bool, saved: bool, path: &Path) -> String {
    match (changed, saved) {
        (false, _) => "Nothing changed: all of it is saved already.".into(),
        (true, true) => format!("Saved in {}", path.display()),
        (true, false) => "Nothing was saved. Add `--yes` to save without a question.".into(),
    }
}

/// Refuse to save an ISIN under another symbol than the one that is known for it now: a share can have been
/// renamed since the preview.
fn check_symbols<'a>(
    folder: &Path,
    shares: impl Iterator<Item = (&'a String, &'a String)>,
) -> Result<()> {
    let known: BTreeMap<String, String> = read_json(&folder.join(SYMBOLS))?.unwrap_or_default();
    for (isin, symbol) in shares.filter(|(isin, _)| !isin.is_empty()) {
        if let Some(now) = known.get(isin).filter(|now| *now != symbol) {
            bail_invalid!(
                "{symbol} was renamed to {now} while this import was waiting, so nothing was saved; run the \
                 command again"
            );
        }
    }
    Ok(())
}

/// Save what the user agreed to, unless another import saved something since the preview.
fn save(folder: &Path, found: &Found) -> Result<()> {
    let broker = found.new.broker;
    alone(folder, || {
        if load(folder, broker)? != found.old {
            bail_invalid!(
                "your saved {} holdings changed while this import was waiting, so nothing was saved; \
                 run the command again",
                broker.name()
            );
        }
        let shares = found.new.holdings.iter();
        check_symbols(folder, shares.map(|h| (&h.isin, &h.symbol)))?;
        let pairs: Vec<(&str, String)> = found
            .new
            .holdings
            .iter()
            .filter(|h| !h.isin.is_empty())
            .map(|h| (h.isin.as_str(), h.symbol.clone()))
            .collect();
        if !pairs.is_empty() {
            isin::add(&folder.join(SYMBOLS), &[], pairs)?;
        }
        write_json(&snapshot_path(folder, broker), &found.new)
    })
}

/// Execute `stockwise holdings`.
pub(super) async fn run(
    action: &HoldingsCommand,
    cfg: &WorkspaceConfig,
    format: OutputFormat,
) -> Result<()> {
    let (file, broker, matches, yes, password) = match action {
        HoldingsCommand::Import {
            file,
            broker,
            matches,
            yes,
            password,
        } => (file, *broker, matches, *yes, password),
        HoldingsCommand::Trades {
            file,
            broker,
            yes,
            password,
        } => {
            return trades::run(file, *broker, *yes, password, format).await;
        }
        HoldingsCommand::Returns { from, to, daily } => {
            let charges = super::returns::named_price_list(cfg.charges);
            let (from, to) = (from.as_deref(), to.as_deref());
            return super::returns::run(&folder()?, from, to, *daily, charges, format).await;
        }
        HoldingsCommand::Rebalance(args) => return rebalance::run(args, cfg, format).await,
        HoldingsCommand::Risk(args) => return risk::run(args, cfg, format),
        #[cfg(feature = "personal")]
        HoldingsCommand::Tax(args) => return tax::run(args, format).await,
        HoldingsCommand::Income {
            overrides,
            as_of,
            days_ahead,
        } => {
            return income::run(
                cfg,
                overrides.as_deref(),
                as_of.as_deref(),
                *days_ahead,
                format,
            )
            .await;
        }
    };
    let folder = folder()?;
    let found = look(
        &YahooFeed::new()?,
        &folder,
        cfg,
        broker,
        file,
        matches,
        password,
    )
    .await?;
    let path = snapshot_path(&folder, broker);
    if format == OutputFormat::Human {
        println!("{}", preview(&found));
    }
    let saved = !found.changed() || agreed(format, yes, "Save these holdings?")?;
    if found.changed() && saved {
        save(&folder, &found)?;
    }
    match format {
        OutputFormat::Human => println!("{}", outcome(found.changed(), saved, &path)),
        OutputFormat::Json => {
            let new = &found.new;
            let out = json!({
                "broker": new.broker,
                "as_of": new.as_of,
                "holdings": new.holdings,
                "left_out": new.left_out,
                "also_typed": found.typed,
                "notes": found.notes,
                "changed": found.changed(),
                "saved": saved,
                "path": path,
            });
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        OutputFormat::Csv => {
            println!("{}", preview_csv(&found.new));
            for note in &found.notes {
                eprintln!("note: {note}");
            }
            if !saved {
                eprintln!("note: nothing was saved; add `--yes`");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
