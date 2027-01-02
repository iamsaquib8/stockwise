//! Dated buys and sells from a broker's file: saved as traded, joined over several files, and
//! compared with the imported holdings.

use super::groww::{self, TradesFile};
use super::{
    Broker, FORMAT, PasswordArgs, SYMBOLS, Snapshot, agreed, alone, day, folder, load, outcome,
    own, read_json, table, write_json, zerodha,
};
use crate::cli::error::bail_invalid;
use crate::cli::{OutputFormat, csv_escape};
use anyhow::Result;
use chrono::{DateTime, FixedOffset, NaiveDate, NaiveTime};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use stockwise_types::{InstrumentId, Side, Split, SplitRatio};
use stockwise_venues::{MarketFeed, YahooFeed};

/// One order that was carried out, or one of its parts if the file has a line for each. `quantity` and `price` are those of the day, not adjusted for later
/// splits and bonus issues; see [`held`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::cli) struct Trade {
    /// Only for not adding a trade twice.
    pub id: String,
    /// Trading day in India.
    pub date: NaiveDate,
    pub time: Option<NaiveTime>,
    #[serde(with = "side")]
    pub side: Side,
    /// A split of the face value gives a share a new one, so this does not tell shares apart.
    pub isin: String,
    /// The share, as prices are asked for.
    pub symbol: String,
    pub name: String,
    pub exchange: String,
    pub quantity: Decimal,
    /// As in the file, or `value / quantity`, rounded.
    pub price: Decimal,
    /// Money of the whole trade before charges.
    pub value: Decimal,
    pub currency: String,
    /// All charges of the trade; `None` when the file does not say, which is not zero.
    pub charges: Option<Decimal>,
}

/// `buy` and `sell`.
mod side {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};
    use stockwise_types::Side;

    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "serde asks for a reference"
    )]
    pub fn serialize<S: Serializer>(side: &Side, to: S) -> Result<S::Ok, S::Error> {
        to.serialize_str(name(*side))
    }

    pub const fn name(side: Side) -> &'static str {
        match side {
            Side::Buy => "buy",
            Side::Sell => "sell",
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<Side, D::Error> {
        match String::deserialize(from)?.as_str() {
            "buy" => Ok(Side::Buy),
            "sell" => Ok(Side::Sell),
            _ => Err(D::Error::custom("a side is `buy` or `sell`")),
        }
    }
}

impl Trade {
    /// The symbol without its exchange, as in the broker's file.
    pub(in crate::cli) fn stem(&self) -> &str {
        stem(&self.symbol)
    }
}

/// `trade` as the desk marks it. Quantity and price stay those of the day.
pub(super) fn for_chart(trade: &Trade) -> Result<stockwise_tui::ChartTrade> {
    let at = trade
        .date
        .and_time(trade.time.unwrap_or_default())
        .and_utc();
    Ok(stockwise_tui::ChartTrade {
        instrument: trade.symbol.parse()?,
        day: i64::from(trade.date.to_epoch_days()),
        // Only for the order within a day.
        at_ns: at.timestamp_nanos_opt().unwrap_or(0),
        side: trade.side,
        qty: trade.quantity,
        price: trade.price,
        who: "you".into(),
    })
}

fn stem(symbol: &str) -> &str {
    symbol
        .strip_suffix(".NS")
        .or_else(|| symbol.strip_suffix(".BO"))
        .unwrap_or(symbol)
}

/// Every trade imported from one broker, oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Trades {
    pub format: u32,
    pub broker: Broker,
    pub trades: Vec<Trade>,
}

pub(super) fn path(folder: &Path, broker: Broker) -> PathBuf {
    folder.join(format!("{}-trades.json", broker.id()))
}

pub(super) fn saved(folder: &Path, broker: Broker) -> Result<Vec<Trade>> {
    let path = path(folder, broker);
    let Some(saved): Option<Trades> = read_json(&path)? else {
        return Ok(Vec::new());
    };
    if saved.format > FORMAT {
        bail_invalid!(
            "`{}` was saved by a newer StockWise; update this one",
            path.display()
        );
    }
    Ok(saved.trades)
}

pub(super) fn save(folder: &Path, broker: Broker, trades: &[Trade]) -> Result<()> {
    let all = Trades {
        format: FORMAT,
        broker,
        trades: trades.to_vec(),
    };
    write_json(&path(folder, broker), &all)
}

/// What a file adds to the saved trades.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Merged {
    pub all: Vec<Trade>,
    pub added: usize,
    /// Saved before with a smaller quantity or another value, as when that file was made while the order
    /// was still being filled. The new file counts.
    pub corrected: usize,
    /// Saved before with a larger quantity, as when a file made while the order was still being filled
    /// is imported after a newer one. The saved numbers count.
    pub kept: usize,
}

/// Join `new` with the `saved` trades, or say which order the two contradict each other on. `known` has
/// the symbol of each ISIN the holdings import matched.
pub(super) fn merge(
    saved: &[Trade],
    new: Vec<Trade>,
    known: &BTreeMap<String, String>,
) -> Result<Merged, String> {
    let mut all: BTreeMap<String, Trade> =
        saved.iter().map(|t| (t.id.clone(), t.clone())).collect();
    let (mut added, mut corrected, mut kept) = (0, 0, 0);
    for trade in new {
        let Some(old) = all.get(&trade.id) else {
            added += 1;
            all.insert(trade.id.clone(), trade);
            continue;
        };
        // A new ISIN alone is still the same share, after a split of its face value.
        let other_share = old.isin != trade.isin && old.stem() != trade.stem();
        if other_share || old.side != trade.side {
            let what = |t: &Trade| format!("a {} of {} ({})", side::name(t.side), t.symbol, t.isin);
            return Err(format!(
                "an order of {} is saved as {}, but the file has it as {}; nothing was loaded",
                trade.date,
                what(old),
                what(&trade)
            ));
        }
        // What is filled of an order only grows, so the smaller quantity is the older state.
        if trade.quantity < old.quantity {
            kept += 1;
            continue;
        }
        corrected += usize::from((old.quantity, old.value) != (trade.quantity, trade.value));
        all.insert(trade.id.clone(), trade);
    }
    let mut all: Vec<Trade> = all.into_values().collect();
    name_shares(&mut all, known);
    all.sort_by(|a, b| (a.date, a.time, &a.id).cmp(&(b.date, b.time, &b.id)));
    Ok(Merged {
        all,
        added,
        corrected,
        kept,
    })
}

/// Give each trade the symbol of its share. One share can be traded on both exchanges, and is one holding, under
/// its NSE symbol. `known` has the symbol of each ISIN that the holdings import matched.
pub(super) fn name_shares(trades: &mut [Trade], known: &BTreeMap<String, String>) {
    let on_nse: BTreeSet<String> = trades
        .iter()
        .filter(|t| t.exchange == "NSE")
        .map(|t| t.stem().to_string())
        .collect();
    // A split of the face value changes the end of an ISIN. The start names the company.
    let company = |isin: &str| isin.get(..7).map(str::to_string);
    let of_company: BTreeMap<_, &String> = known
        .iter()
        .map(|(isin, symbol)| ((company(isin), stem(symbol).to_string()), symbol))
        .collect();
    // A share of another country has neither ending and keeps its name.
    for trade in trades.iter_mut().filter(|t| t.stem() != t.symbol) {
        let own = (company(&trade.isin), trade.stem().to_string());
        let found = known.get(&trade.isin).or(of_company.get(&own).copied());
        trade.symbol = match found {
            Some(symbol) => symbol.clone(),
            None if on_nse.contains(trade.stem()) => format!("{}.NS", trade.stem()),
            None => format!("{}.BO", trade.stem()),
        };
    }
}

/// The day in India at a moment.
pub(in crate::cli) fn india(ns: i64) -> NaiveDate {
    let zone = FixedOffset::east_opt(19_800).expect("5:30 is a valid offset");
    DateTime::from_timestamp_nanos(ns)
        .with_timezone(&zone)
        .date_naive()
}

/// Splits and bonus issues of a share since its first trade, or why they are not known.
pub(in crate::cli) type Splits = BTreeMap<String, Result<Vec<Split>, String>>;

/// Ask `feed` for the splits of every share in `trades`.
pub(in crate::cli) async fn splits(feed: &dyn MarketFeed, trades: &[Trade], now_ns: i64) -> Splits {
    const DAY_NS: i64 = 86_400 * 1_000_000_000;
    let mut first: BTreeMap<&str, NaiveDate> = BTreeMap::new();
    for trade in trades {
        first.entry(&trade.symbol).or_insert(trade.date);
    }
    let mut splits = Splits::new();
    for (symbol, day) in first {
        let midnight = day.and_time(NaiveTime::MIN).and_utc();
        let from_ns = midnight.timestamp_nanos_opt().unwrap_or(0) - DAY_NS;
        let found = match symbol.parse::<InstrumentId>() {
            Ok(id) => feed.fetch_history(&id, "1d", from_ns, now_ns).await,
            Err(err) => {
                splits.insert(symbol.to_string(), Err(err.to_string()));
                continue;
            }
        };
        let found = match found {
            // A listed ratio that is no split leaves the number of shares alone.
            Ok(history) => Ok(history.splits),
            Err(err) => Err(err.to_string()),
        };
        splits.insert(symbol.to_string(), found);
    }
    splits
}

/// Shares of `symbol` at the end of `day` that follow from `trades`, which are oldest first. A split
/// counts for what was traded before its first day. A fraction of a share it leaves is paid out in cash.
pub(in crate::cli) fn held(
    trades: &[Trade],
    symbol: &str,
    splits: &[Split],
    day: NaiveDate,
) -> Decimal {
    let mut splits: Vec<_> = splits
        .iter()
        .filter_map(|s| Some((india(s.ex_ns), s.ratio?)))
        .filter(|(ex, _)| *ex <= day)
        .collect();
    splits.sort_by_key(|(ex, _)| *ex);
    let mut splits = splits.into_iter().peekable();
    let after =
        |held: Decimal, ratio: SplitRatio| ratio.qty(held).map_or(held, |held| held.floor());
    let mut held = Decimal::ZERO;
    let own = trades
        .iter()
        .filter(|t| t.symbol == symbol && t.date <= day);
    for trade in own {
        while let Some((_, ratio)) = splits.next_if(|(ex, _)| *ex <= trade.date) {
            held = after(held, ratio);
        }
        held += match trade.side {
            Side::Buy => trade.quantity,
            Side::Sell => -trade.quantity,
        };
    }
    splits.fold(held, |held, (_, ratio)| after(held, ratio))
}

/// A share whose number differs between the trades and the holdings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::cli) struct Difference {
    pub symbol: String,
    /// `None` when it is not known whether the share was split.
    pub from_trades: Option<Decimal>,
    pub in_holdings: Decimal,
    pub why_unknown: Option<String>,
}

/// Every share that `trades` and the imported holdings do not agree on.
pub(super) fn compare(
    trades: &[Trade],
    splits: &Splits,
    holdings: &Snapshot,
    today: NaiveDate,
) -> Vec<Difference> {
    let day = holdings.as_of.unwrap_or(today);
    // A share the holdings have no symbol for is still held, and found by its ISIN.
    let by_isin: BTreeMap<&str, &str> = trades
        .iter()
        .map(|t| (t.isin.as_str(), t.symbol.as_str()))
        .collect();
    let left_out = holdings.left_out.iter().map(|l| {
        let symbol = by_isin.get(l.isin.as_str()).copied();
        (symbol.unwrap_or(&l.name), l.quantity)
    });
    let listed = holdings
        .holdings
        .iter()
        .map(|h| (h.symbol.as_str(), h.quantity));
    // Two rows can be of one symbol, as after a rename.
    let mut sums: BTreeMap<&str, Decimal> = BTreeMap::new();
    for (symbol, quantity) in listed.chain(left_out) {
        *sums.entry(symbol).or_default() += quantity;
    }
    let listed = sums;
    let traded = trades.iter().map(|t| t.symbol.as_str());
    let shares: BTreeSet<&str> = traded.chain(listed.keys().copied()).collect();
    shares
        .into_iter()
        .filter_map(|symbol| {
            let in_holdings = listed.get(symbol).copied().unwrap_or_default();
            let (from_trades, why_unknown) = match splits.get(symbol) {
                Some(Err(why)) => (None, Some(why.clone())),
                Some(Ok(splits)) => (Some(held(trades, symbol, splits, day)), None),
                None => (Some(Decimal::ZERO), None),
            };
            (from_trades != Some(in_holdings)).then(|| Difference {
                symbol: symbol.to_string(),
                from_trades,
                in_holdings,
                why_unknown,
            })
        })
        .collect()
}

/// What an import would do, for the user to agree to.
#[derive(Debug)]
struct Found {
    file: TradesFile,
    /// The saved trades that were joined with.
    old: Vec<Trade>,
    merged: Merged,
    changed: bool,
    /// `None` without imported holdings.
    differences: Option<Vec<Difference>>,
    as_of: Option<NaiveDate>,
}

async fn look(
    feed: &dyn MarketFeed,
    folder: &Path,
    broker: Broker,
    file: &Path,
    now_ns: i64,
    password: &PasswordArgs,
) -> Result<Found> {
    let tables = table::read_with_password(file, password)?;
    let mut known = None;
    let read = match broker {
        Broker::Groww => groww::trades(&tables),
        Broker::Zerodha => zerodha::trades(&tables),
        Broker::Csv => {
            let map = read_json(&folder.join(SYMBOLS))?.unwrap_or_default();
            let read = own::trades(&tables, &map);
            known = Some(map);
            read
        }
    };
    let read = match read {
        Ok(read) => read,
        Err(why) => bail_invalid!("cannot use `{}`: {why}", file.display()),
    };
    if let Some(late) = read.trades.iter().find(|t| t.date > india(now_ns)) {
        bail_invalid!(
            "cannot use `{}`: it has a trade of {}, which is in the future",
            file.display(),
            late.date
        );
    }
    let saved = saved(folder, broker)?;
    let known = match known {
        Some(known) => known,
        None => read_json(&folder.join(SYMBOLS))?.unwrap_or_default(),
    };
    let merged = match merge(&saved, read.trades.clone(), &known) {
        Ok(merged) => merged,
        Err(why) => bail_invalid!("cannot use `{}`: {why}", file.display()),
    };
    let holdings = load(folder, broker)?;
    let differences = match &holdings {
        Some(holdings) => {
            let splits = splits(feed, &merged.all, now_ns).await;
            Some(compare(&merged.all, &splits, holdings, india(now_ns)))
        }
        None => None,
    };
    Ok(Found {
        changed: merged.all != saved,
        file: read,
        old: saved,
        merged,
        differences,
        as_of: holdings.and_then(|h| h.as_of),
    })
}

fn preview(found: &Found, broker: Broker) -> String {
    let (trades, merged) = (&found.file.trades, &found.merged);
    let mut out = format!("{} trades: {} in the file", broker.name(), trades.len());
    let days = trades.iter().map(|t| t.date);
    if let Some((first, last)) = days.clone().min().zip(days.max()) {
        out += &format!(", from {first} to {last}");
    }
    for (side, verb) in [(Side::Buy, "bought"), (Side::Sell, "sold")] {
        let own = || trades.iter().filter(|t| t.side == side);
        let sum = own().try_fold(Decimal::ZERO, |sum, t| sum.checked_add(t.value));
        if let Some(sum) = sum {
            out += &format!(
                "\n{verb} {} times for {:.2} INR",
                own().count(),
                sum.round_dp(2)
            );
        }
    }
    out += &format!(
        "\n{} new, {} saved before",
        merged.added,
        trades.len() - merged.added
    );
    if merged.corrected > 0 {
        out += &format!(
            "\n{} saved before with a smaller quantity or another value; the numbers of this file count",
            merged.corrected
        );
    }
    if merged.kept > 0 {
        out += &format!(
            "\n{} saved before with a larger quantity; the saved numbers count",
            merged.kept
        );
    }
    for (status, count) in &found.file.not_done {
        out += &format!("\nLeft out, not carried out: {count} {status}");
    }
    for (segment, count) in &found.file.other_segments {
        out += &format!("\nLeft out, not shares: {count} in the segment {segment}");
    }
    let missing_charges = trades.iter().filter(|t| t.charges.is_none()).count();
    if broker == Broker::Csv {
        if missing_charges == trades.len() && missing_charges > 0 {
            out += "\nCharges: not in this file, so they are not known. `stockwise holdings returns` \
                    estimates them only if `charges` is set in your settings.";
        } else if missing_charges > 0 {
            out += &format!(
                "\nCharges: not known for {missing_charges} of {} trades. `stockwise holdings returns` \
                 estimates those only if `charges` is set in your settings.",
                trades.len()
            );
        } else if !trades.is_empty()
            && let Some(sum) = trades
                .iter()
                .try_fold(Decimal::ZERO, |sum, t| sum.checked_add(t.charges?))
        {
            out += &format!("\nCharges: {:.2} INR from this file.", sum.round_dp(2));
        }
    } else if missing_charges > 0 {
        out += &format!(
            "\nCharges: not in this file, so they are not known. They are not counted as zero: \
             `stockwise holdings returns` estimates them with {}'s price list.",
            broker.name()
        );
    }
    out += "\n\n";
    let Some(differences) = &found.differences else {
        out += "To check these trades against your shares, import your holdings too: \
                stockwise holdings import <FILE> --broker ";
        out += broker.id();
        return out;
    };
    if differences.is_empty() {
        out += &format!("The trades explain all your holdings {}.", day(found.as_of));
        return out;
    }
    out += &format!("Not the same as your holdings {}:", day(found.as_of));
    for d in differences {
        out += &match (&d.from_trades, &d.why_unknown) {
            (Some(n), _) => format!(
                "\n  {}: {n} from trades, {} in holdings",
                d.symbol, d.in_holdings
            ),
            (None, why) => format!(
                "\n  {}: {} in holdings; not compared, because its splits are not known ({})",
                d.symbol,
                d.in_holdings,
                why.as_deref().unwrap_or("no answer")
            ),
        };
    }
    out += "\nA file has only the orders of its period. Shares from an IPO, a gift, a demerger or another \
            broker are in none.";
    out
}

fn csv(trades: &[Trade]) -> String {
    let mut out = String::from(
        "date,time,side,symbol,isin,name,exchange,quantity,price,value,currency,charges",
    );
    for t in trades {
        let cells = [
            t.date.to_string(),
            t.time.map_or_else(String::new, |time| time.to_string()),
            side::name(t.side).to_string(),
            t.symbol.clone(),
            t.isin.clone(),
            t.name.clone(),
            t.exchange.clone(),
            t.quantity.to_string(),
            t.price.to_string(),
            t.value.to_string(),
            t.currency.clone(),
            t.charges.map_or_else(String::new, |c| c.to_string()),
        ];
        out.push('\n');
        out += &cells.map(|cell| csv_escape(&cell)).join(",");
    }
    out
}

/// Save what the user agreed to, unless another import saved something since the preview.
fn save_agreed(folder: &Path, broker: Broker, found: &Found) -> Result<()> {
    alone(folder, || {
        if saved(folder, broker)? != found.old {
            bail_invalid!(
                "your saved {} trades changed while this import was waiting, so nothing was saved; \
                 run the command again",
                broker.name()
            );
        }
        let trades = found.merged.all.iter();
        super::check_symbols(folder, trades.map(|t| (&t.isin, &t.symbol)))?;
        save(folder, broker, &found.merged.all)
    })
}

/// Execute `stockwise holdings trades`.
pub(super) async fn run(
    file: &Path,
    broker: Broker,
    yes: bool,
    password: &PasswordArgs,
    format: OutputFormat,
) -> Result<()> {
    let folder = folder()?;
    let now_ns = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(i64::MAX);
    let found = look(&YahooFeed::new()?, &folder, broker, file, now_ns, password).await?;
    if format == OutputFormat::Human {
        println!("{}\n", preview(&found, broker));
    }
    let path = path(&folder, broker);
    let saved = !found.changed || agreed(format, yes, "Save these trades?")?;
    if found.changed && saved {
        save_agreed(&folder, broker, &found)?;
    }
    match format {
        OutputFormat::Human => println!("{}", outcome(found.changed, saved, &path)),
        OutputFormat::Json => {
            let out = json!({
                "broker": broker,
                "trades": found.file.trades,
                "added": found.merged.added,
                "corrected": found.merged.corrected,
                "kept": found.merged.kept,
                "not_executed": found.file.not_done,
                "other_segments": found.file.other_segments,
                "holdings_as_of": found.as_of,
                "differences": found.differences,
                "changed": found.changed,
                "saved": saved,
                "path": path,
            });
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        OutputFormat::Csv => {
            println!("{}", csv(&found.file.trades));
            let missing_charges = found
                .file
                .trades
                .iter()
                .filter(|t| t.charges.is_none())
                .count();
            if broker == Broker::Csv && missing_charges > 0 {
                eprintln!(
                    "note: charges are not known for {missing_charges} of {} trades",
                    found.file.trades.len()
                );
            }
            for (segment, count) in &found.file.other_segments {
                eprintln!("note: left out, not shares: {count} in the segment {segment}");
            }
            if !saved {
                eprintln!("note: nothing was saved; add `--yes`");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "trades_tests.rs"]
mod tests;
