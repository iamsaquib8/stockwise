//! `order trades`: every paper trade from its first buy to its last sale, and what it earned. It only reads.

use super::error::bail_invalid;
use super::exchange_time::local_date;
use super::monthly::strategy_of;
use super::quotes::utc_time;
use super::{OutputFormat, account, csv_escape, paper, run_log, symbols};
use anyhow::{Context, Result};
use chrono::NaiveDate;
use rust_decimal::{Decimal, RoundingStrategy};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use stockwise_engine::benchmark::display_money;
use stockwise_engine::returns::plain_name;
use stockwise_engine::{OrderNote, PaperBackplane, RoundTrip, TripState};
use stockwise_types::{Currency, InstrumentId, Side};

/// What is written down about orders, by their ids.
type Notes = BTreeMap<String, OrderNote>;

/// Who traded what no strategy did: `order`, the desk or an AI app.
const YOU: &str = "you";

/// Which trades to show.
#[derive(Debug, Default)]
pub(super) struct Filter {
    strategy: Option<String>,
    symbols: Vec<InstrumentId>,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
}

impl Filter {
    pub(super) fn new(
        (strategy, symbols): (Option<&str>, &[String]),
        from: Option<&str>,
        to: Option<&str>,
    ) -> Result<Self> {
        let day = |flag: &str, raw: Option<&str>| -> Result<Option<NaiveDate>> {
            let Some(raw) = raw else { return Ok(None) };
            match NaiveDate::parse_from_str(raw.trim(), "%Y-%m-%d") {
                Ok(day) => Ok(Some(day)),
                Err(_) => bail_invalid!("`{flag} {raw}` is not a day; write it like 2027-01-31"),
            }
        };
        let (from, to) = (day("--from", from)?, day("--to", to)?);
        if from.zip(to).is_some_and(|(from, to)| from > to) {
            bail_invalid!("`--from` is after `--to`");
        }
        Ok(Self {
            strategy: strategy.map(|s| s.trim().to_string()),
            symbols: symbols
                .iter()
                .map(|s| Ok(symbols::parse(s)?.canonical()))
                .collect::<Result<_>>()?,
            from,
            to,
        })
    }
}

/// One round trip, or what is still held.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct Row {
    pub(super) symbol: String,
    /// `closed`, `part_closed` for what was sold of an open position, or `open`.
    pub(super) status: &'static str,
    /// `long`, or `short` for one that began with a sale.
    pub(super) side: &'static str,
    /// Names of the strategies, and `you`.
    traded_by: Vec<String>,
    /// More than one traded it, so nobody knows whose the shares were.
    pub(super) shared: bool,
    /// Days at the exchange of the share.
    pub(super) first_day: NaiveDate,
    pub(super) last_day: Option<NaiveDate>,
    first_time: String,
    last_time: Option<String>,
    days_held: Option<i64>,
    pub(super) quantity: Decimal,
    pub(super) entry_price: Option<Decimal>,
    pub(super) exit_price: Option<Decimal>,
    entry_value: Decimal,
    exit_value: Option<Decimal>,
    charges: Decimal,
    pub(super) result: Option<Decimal>,
    pub(super) result_pct: Option<Decimal>,
    currency: String,
    /// Notes on its orders, by the ids of the orders.
    pub(super) notes: Vec<String>,
    /// Why a strategy sent them.
    pub(super) reasons: Vec<String>,
    #[serde(skip)]
    pub(super) of: Currency,
}

/// What the rows with a result add up to in one currency.
#[derive(Debug, Clone, PartialEq, Serialize)]
struct Total {
    currency: String,
    /// Rows with a result.
    trades: usize,
    charges: Decimal,
    result: Decimal,
    #[serde(skip)]
    of: Currency,
}

#[derive(Debug, Default, Serialize)]
struct Trades {
    /// The paper account, once there are several.
    #[serde(skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    trades: Vec<Row>,
    /// One for each currency.
    totals: Vec<Total>,
    /// Rows with a result that are in no total, because others than the chosen strategy traded them too.
    not_in_totals: usize,
}

fn exact(amount: Decimal) -> Decimal {
    amount.normalize()
}

/// Enough digits for any price; an average can have endless ones.
fn average(price: Decimal) -> Decimal {
    let price = price.round_dp_with_strategy(8, RoundingStrategy::MidpointAwayFromZero);
    price.normalize()
}

impl Row {
    /// The strategies that traded it, without `you`.
    pub(super) fn strategies(&self) -> impl Iterator<Item = &str> {
        self.traded_by
            .iter()
            .map(String::as_str)
            .filter(|by| *by != YOU)
    }

    /// Changes with every fill.
    pub(super) fn state(&self) -> String {
        let (last, qty) = (self.last_time.as_deref(), self.quantity);
        format!("{} {} {last:?} {qty};", self.symbol, self.first_time)
    }

    fn of(trip: &RoundTrip, known: &BTreeSet<String>, notes: &Notes) -> Self {
        let written = |of: fn(&OrderNote) -> Option<&String>| -> Vec<String> {
            let own = trip.order_ids.iter().filter_map(|id| notes.get(id));
            own.filter_map(of).cloned().collect()
        };
        let by: BTreeSet<Option<&str>> = trip
            .order_ids
            .iter()
            .map(|id| strategy_of(id, known))
            .collect();
        let day = |ns| local_date(&trip.instrument, ns);
        let (first_day, last_day) = (day(trip.first_ns), trip.last_ns.map(day));
        let pct = trip.result_pct();
        Self {
            symbol: plain_name(&trip.instrument),
            status: match trip.state {
                TripState::Closed => "closed",
                TripState::PartClosed => "part_closed",
                TripState::Open => "open",
            },
            side: match trip.side {
                Side::Buy => "long",
                Side::Sell => "short",
            },
            shared: by.len() > 1,
            traded_by: by
                .into_iter()
                .map(|name| name.unwrap_or(YOU).to_string())
                .collect(),
            first_day,
            last_day,
            first_time: utc_time(trip.first_ns),
            last_time: trip.last_ns.map(utc_time),
            days_held: last_day.map(|last| (last - first_day).num_days()),
            quantity: exact(trip.qty),
            entry_price: trip.entry_price().map(average),
            exit_price: trip.exit_price().map(average),
            entry_value: exact(trip.entry_value),
            exit_value: trip.exit_value.map(exact),
            charges: exact(trip.charges),
            result: trip.result.map(exact),
            result_pct: pct
                .map(|p| p.round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero)),
            currency: trip.currency.code().to_string(),
            notes: written(|found| found.note.as_ref()),
            reasons: written(|found| found.reason.as_ref()),
            of: trip.currency,
        }
    }
}

/// The rows that `filter` lets through. `known` has the names that `run` was started with.
fn list(
    trips: &[RoundTrip],
    (known, notes): (&BTreeSet<String>, &Notes),
    filter: &Filter,
) -> Result<Trades> {
    let rows: Vec<(&RoundTrip, Row)> = (trips.iter())
        .map(|t| (t, Row::of(t, known, notes)))
        .collect();
    let traded = |row: &Row, name: &str| row.traded_by.iter().any(|by| by == name);
    if let Some(name) = &filter.strategy
        && !rows.iter().any(|(_, row)| traded(row, name))
    {
        let names: BTreeSet<&str> = rows
            .iter()
            .flat_map(|(_, row)| row.traded_by.iter().map(String::as_str))
            .collect();
        if names.is_empty() {
            bail_invalid!(
                "no paper trade of a strategy named `{name}`: there are no paper trades yet"
            );
        }
        let names: Vec<&str> = names.into_iter().collect();
        bail_invalid!(
            "no paper trade of a strategy named `{name}`; these traded: {}",
            names.join(", ")
        );
    }
    let mut out = Trades::default();
    let mut totals: BTreeMap<Currency, Total> = BTreeMap::new();
    for (trip, row) in rows {
        // A result belongs to the day of the last trade.
        let day = row.last_day.unwrap_or(row.first_day);
        let shown = filter.strategy.as_ref().is_none_or(|s| traded(&row, s))
            && (filter.symbols.is_empty() || filter.symbols.contains(&trip.instrument.canonical()))
            && filter.from.is_none_or(|from| day >= from)
            && filter.to.is_none_or(|to| day <= to);
        if !shown {
            continue;
        }
        match row.result {
            // Its result is not that of the chosen strategy alone.
            Some(_) if filter.strategy.is_some() && row.shared => out.not_in_totals += 1,
            Some(result) => {
                let total = totals.entry(row.of).or_insert_with(|| Total {
                    currency: row.currency.clone(),
                    trades: 0,
                    charges: Decimal::ZERO,
                    result: Decimal::ZERO,
                    of: row.of,
                });
                let sum = |a: Decimal, b| a.checked_add(b).context("a total is too large");
                total.trades += 1;
                total.charges = exact(sum(total.charges, row.charges)?);
                total.result = exact(sum(total.result, result)?);
            }
            None => {}
        }
        out.trades.push(row);
    }
    out.totals = totals.into_values().collect();
    Ok(out)
}

fn signed(amount: Decimal, text: &str) -> String {
    let plus = if amount > Decimal::ZERO { "+" } else { "" };
    format!("{plus}{text}")
}

fn table(found: &Trades) -> String {
    const NONE: &str = "-";
    let dash = || NONE.to_string();
    let head = [
        "SHARE", "WHO", "FIRST", "LAST", "DAYS", "QTY", "AVG IN", "AVG OUT", "CHARGES", "RESULT",
        "%", "CCY", "",
    ];
    let mut lines: Vec<[String; 13]> = vec![head.map(String::from)];
    for row in &found.trades {
        let money = |amount| display_money(amount, row.of);
        let price = |price: Option<Decimal>| {
            let round =
                |p: Decimal| p.round_dp_with_strategy(4, RoundingStrategy::MidpointAwayFromZero);
            price.map_or_else(dash, |p| round(p).normalize().to_string())
        };
        let mut notes = Vec::new();
        notes.extend((row.side == "short").then_some("short"));
        notes.extend(match row.status {
            "open" => Some("still open"),
            "part_closed" => Some("part of an open one"),
            _ => None,
        });
        notes.extend(row.shared.then_some("shared"));
        lines.push([
            row.symbol.clone(),
            row.traded_by.join("+"),
            row.first_day.to_string(),
            row.last_day.map_or_else(dash, |d| d.to_string()),
            row.days_held.map_or_else(dash, |d| d.to_string()),
            row.quantity.to_string(),
            price(row.entry_price),
            price(row.exit_price),
            money(row.charges),
            row.result.map_or_else(dash, |r| signed(r, &money(r))),
            row.result_pct
                .map_or_else(dash, |p| signed(p, &format!("{p:.2}"))),
            row.currency.clone(),
            notes.join(", "),
        ]);
    }
    let width = |n: usize| {
        lines
            .iter()
            .map(|l| l[n].chars().count())
            .max()
            .unwrap_or(0)
    };
    let widths: Vec<usize> = (0..head.len()).map(width).collect();
    let mut out = String::new();
    for (n, line) in lines.iter().enumerate() {
        let cells = line.iter().zip(&widths).enumerate().map(|(n, (cell, w))| {
            // Text to the left, numbers to the right.
            if matches!(n, 0..=3 | 11 | 12) {
                format!("{cell:<w$}")
            } else {
                format!("{cell:>w$}")
            }
        });
        let text = cells.collect::<Vec<_>>().join("  ");
        out += text.trim_end();
        out.push('\n');
        // The first line is the head.
        let row = n.checked_sub(1).and_then(|n| found.trades.get(n));
        for note in row.into_iter().flat_map(|row| &row.notes) {
            out += &format!("    note: {note}\n");
        }
    }
    for total in &found.totals {
        let money = |amount| display_money(amount, total.of);
        let s = if total.trades == 1 { "" } else { "s" };
        out += &format!(
            "\nResult in {}: {} from {} trade{s}, after charges of {}",
            total.currency,
            signed(total.result, &money(total.result)),
            total.trades,
            money(total.charges)
        );
    }
    if found.trades.iter().any(|row| row.shared) {
        out += "\nshared: more than one traded this share at the same time, and the account does not say whose \
                shares were sold.";
    }
    if found.not_in_totals > 0 {
        out += &format!(
            "\nNot in the result: {} shared with others.",
            found.not_in_totals
        );
    }
    out.trim_end().to_string()
}

fn csv(found: &Trades) -> String {
    let mut out = String::from(
        "symbol,status,side,traded_by,shared,first_day,last_day,first_time,last_time,days_held,quantity,entry_price,\
         exit_price,entry_value,exit_value,charges,result,result_pct,currency,notes,reasons",
    );
    let cell = |v: Option<Decimal>| v.map(|v| v.to_string()).unwrap_or_default();
    for row in &found.trades {
        let cells = [
            row.symbol.clone(),
            row.status.into(),
            row.side.into(),
            row.traded_by.join("+"),
            row.shared.to_string(),
            row.first_day.to_string(),
            row.last_day.map(|d| d.to_string()).unwrap_or_default(),
            row.first_time.clone(),
            row.last_time.clone().unwrap_or_default(),
            row.days_held.map(|d| d.to_string()).unwrap_or_default(),
            row.quantity.to_string(),
            cell(row.entry_price),
            cell(row.exit_price),
            row.entry_value.to_string(),
            cell(row.exit_value),
            row.charges.to_string(),
            cell(row.result),
            cell(row.result_pct),
            row.currency.clone(),
            row.notes.join(" | "),
            row.reasons.join(" | "),
        ];
        out.push('\n');
        out += &cells.map(|c| csv_escape(&c)).join(",");
    }
    out
}

/// The trades of the account at `path`, which is only read. `None` when there is no account.
fn read(path: &Path, filter: &Filter) -> Result<Option<Trades>> {
    let paper = PaperBackplane::look(path)
        .with_context(|| format!("failed to read paper ledger at {}", path.display()))?;
    let Some(paper) = paper else { return Ok(None) };
    let runs = run_log::read_all(&run_log::dir_beside(path))?;
    let known = runs
        .into_iter()
        .map(|run| run.settings.name.trim().to_string());
    let about = (&known.collect(), &paper.order_notes()?);
    list(&paper.round_trips()?, about, filter).map(Some)
}

/// Every trade of the account at `path`, the oldest first, for a page that only reads.
pub(super) fn all(path: &Path) -> Result<Vec<Row>> {
    Ok(read(path, &Filter::default())?.unwrap_or_default().trades)
}

/// Execute `stockwise order trades`.
pub(super) fn show(filter: &Filter, format: OutputFormat) -> Result<()> {
    let path = paper::db_path();
    let mut found = read(&path, filter)?.unwrap_or_default();
    found.account = account::label();
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&found)?),
        OutputFormat::Csv => println!("{}", csv(&found)),
        OutputFormat::Human if found.trades.is_empty() => {
            println!("no paper trades here ({})", path.display());
        }
        OutputFormat::Human => println!("{}", table(&found)),
    }
    Ok(())
}

#[cfg(test)]
#[path = "paper_trades_tests.rs"]
mod tests;
