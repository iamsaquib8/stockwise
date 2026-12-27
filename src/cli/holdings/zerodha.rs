//! Zerodha's files from Console. Zerodha does not document their columns. The names here are those that several
//! independent public programs read; a file with others is refused.

use super::Broker;
use super::groww::{
    Held, HoldingsFile, PREAMBLE, TradesFile, as_on, find, is_isin, number, plain, refused,
    share_name,
};
use super::table::Row;
use super::trades::Trade;
use chrono::{Days, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::{BTreeMap, BTreeSet};
use stockwise_types::Side;

/// `Sector` is not used, but only the table of shares has it.
const HOLDINGS: [&str; 8] = [
    "Symbol",
    "ISIN",
    "Sector",
    "Quantity Available",
    "Quantity Discrepant",
    "Quantity Pledged (Margin)",
    "Quantity Pledged (Loan)",
    "Average Price",
];

/// Whether the head of the table has `column`.
fn has(rows: &[Row], column: &str) -> bool {
    let cells = rows.iter().take(PREAMBLE).flat_map(|row| &row.cells);
    cells
        .into_iter()
        .any(|cell| cell.trim().eq_ignore_ascii_case(column))
}

/// Read the holdings file. It has a sheet with the shares, one with the mutual funds, and one that repeats
/// both. The client code above the table is not looked at.
pub(super) fn holdings(tables: &[Vec<Row>]) -> Result<HoldingsFile, String> {
    let (repeated, rest): (Vec<_>, Vec<_>) = tables
        .iter()
        .cloned()
        .partition(|rows| has(rows, "Asset Type") || has(rows, "Instrument Type"));
    let (preamble, at, rows) = find(&rest, HOLDINGS, Broker::Zerodha, "holdings file")?;
    let (mut held, mut bad, mut notes) = (Vec::<Held>::new(), Vec::new(), Vec::new());
    for row in rows {
        let cells = at.map(|column| row.cell(column));
        let [symbol, isin, _, numbers @ ..] = cells;
        // Blank lines, notes under the table, and a line that adds it all up.
        if (isin.is_empty() && numbers.iter().all(|cell| cell.is_empty()))
            || (isin.is_empty() && symbol.to_ascii_lowercase().starts_with("total"))
        {
            continue;
        }
        match share(symbol, isin, numbers) {
            Ok(None) => {}
            Ok(Some(_)) if held.iter().any(|h| h.isin == isin) => {
                bad.push((row.number, "this ISIN is in the file twice"));
            }
            Ok(Some((share, pledged))) => {
                if pledged > Decimal::ZERO {
                    notes.push(format!(
                        "{}: {} shares, of which {pledged} are pledged. Zerodha does not document how its file \
                         counts these, so compare the number with Console",
                        share.name, share.quantity
                    ));
                }
                held.push(share);
            }
            Err(why) => bad.push((row.number, why)),
        }
    }
    if !bad.is_empty() {
        return Err(refused(&bad));
    }
    // The sheet with the funds has no sector. The one that repeats all does.
    let funds = repeated.iter().filter(|rows| !has(rows, "Sector"));
    let funds = funds
        .flatten()
        .filter(|row| row.cells.iter().any(|c| is_isin(c.trim())));
    match funds.count() {
        0 => {}
        1 => notes.push("Left out: 1 mutual fund".into()),
        n => notes.push(format!("Left out: {n} mutual funds")),
    }
    Ok(HoldingsFile {
        as_of: as_on(preamble, "%Y-%m-%d"),
        held,
        notes,
    })
}

/// A share and how many of it are pledged, or `None` for one that was sold.
fn share(
    symbol: &str,
    isin: &str,
    numbers: [&str; 5],
) -> Result<Option<(Held, Decimal)>, &'static str> {
    if !is_isin(isin) {
        return Err("the ISIN is missing or not valid");
    }
    if !plain(symbol, "&-_") {
        return Err("the symbol is missing or not valid");
    }
    let [available, discrepant, margin, loan, cost] =
        numbers.map(|cell| number(cell).filter(|n| *n >= Decimal::ZERO));
    let (Some(available), Some(discrepant), Some(margin), Some(loan)) =
        (available, discrepant, margin, loan)
    else {
        return Err("a quantity is not a number of zero or more");
    };
    let cost = cost.ok_or("the average price is not a number of zero or more")?;
    let out_of_range = "a quantity is out of range";
    let pledged = margin.checked_add(loan).ok_or(out_of_range)?;
    let quantity = available.checked_add(pledged).ok_or(out_of_range)?;
    if quantity.is_zero() && discrepant.is_zero() {
        return Ok(None);
    }
    let symbol = symbol.to_ascii_uppercase();
    let held = Held {
        isin: isin.to_string(),
        name: symbol.clone(),
        symbol: Some(symbol),
        quantity,
        average_price: (!cost.is_zero()).then_some(cost),
        unsure: (!discrepant.is_zero()).then(|| {
            format!(
                "Zerodha marks {discrepant} as discrepant, so the number of shares is not certain"
            )
        }),
    };
    Ok(Some((held, pledged)))
}

/// Written `trade_date` in the CSV file and `Trade Date` in the `.xlsx`.
const TRADES: [&str; 11] = [
    "Symbol",
    "ISIN",
    "Trade Date",
    "Exchange",
    "Segment",
    "Trade Type",
    "Quantity",
    "Price",
    "Trade ID",
    "Order ID",
    "Order Execution Time",
];

/// Read the tradebook. One line is one trade, and an order can have several. The file has no charges.
pub(super) fn trades(tables: &[Vec<Row>]) -> Result<TradesFile, String> {
    let (_, at, rows) = find(tables, TRADES, Broker::Zerodha, "tradebook")?;
    let (mut trades, mut bad) = (Vec::<Trade>::new(), Vec::new());
    let (mut other_segments, mut ids) = (BTreeMap::new(), BTreeSet::new());
    let mut without_id: BTreeMap<String, usize> = BTreeMap::new();
    for row in rows {
        let cells = at.map(|column| row.cell(column));
        // Blank lines and notes under the table.
        if cells[1..].iter().all(|cell| cell.is_empty()) {
            continue;
        }
        let segment = cells[4].to_ascii_uppercase();
        // It is printed. No segment has a digit, but a client code or a tax number in the wrong column does.
        let is_name = plain(&segment, "&-_") && !segment.contains(|c: char| c.is_ascii_digit());
        if segment != "EQ" && segment.len() <= 12 && is_name {
            *other_segments.entry(segment).or_default() += 1;
            continue;
        }
        match trade(cells) {
            Ok(mut trade) => {
                // Nothing tells two such lines apart, and both are trades. Every file has whole days, so
                // counting them gives the same ids again.
                if cells[8].is_empty() {
                    let same = without_id.entry(trade.id.clone()).or_default();
                    *same += 1;
                    trade.id += &format!("-{same}");
                }
                if ids.insert(trade.id.clone()) {
                    trades.push(trade);
                } else {
                    bad.push((row.number, "this trade is in the file twice"));
                }
            }
            Err(why) => bad.push((row.number, why)),
        }
    }
    if bad.is_empty() {
        Ok(TradesFile {
            trades,
            not_done: BTreeMap::new(),
            other_segments,
        })
    } else {
        Err(refused(&bad))
    }
}

fn trade(cells: [&str; 11]) -> Result<Trade, &'static str> {
    let [
        symbol,
        isin,
        date,
        exchange,
        segment,
        side,
        quantity,
        price,
        trade_id,
        order_id,
        at,
    ] = cells;
    if !segment.eq_ignore_ascii_case("EQ") {
        return Err("the segment is missing or not valid");
    }
    if isin.is_empty() {
        return Err(
            "the ISIN is missing, so it is not certain which share it is; if you know it, write it into the file",
        );
    }
    if !is_isin(isin) {
        return Err("the ISIN is not valid");
    }
    if !plain(symbol, "&-_") {
        return Err("the symbol is missing or not valid");
    }
    let (side, side_name) = match side.to_ascii_lowercase().as_str() {
        "buy" => (Side::Buy, "buy"),
        "sell" => (Side::Sell, "sell"),
        _ => return Err("the trade type is neither buy nor sell"),
    };
    let positive = |text| number(text).filter(|n| *n > Decimal::ZERO);
    let quantity = positive(quantity).ok_or("the quantity is not a positive number")?;
    let price = positive(price).ok_or("the price is not a positive number")?;
    let value = quantity
        .checked_mul(price)
        .ok_or("the value is out of range")?
        .normalize();
    let exchange = exchange.to_ascii_uppercase();
    if !["NSE", "BSE"].contains(&exchange.as_str()) {
        return Err("the exchange is neither NSE nor BSE");
    }
    // A spreadsheet that takes the number for an amount shows it as 1.1E+15, and digits are lost.
    let [trade_id, order_id] = [trade_id, order_id].map(|id| id.strip_suffix(".0").unwrap_or(id));
    if [trade_id, order_id]
        .iter()
        .any(|id| !id.is_empty() && !plain(id, "-"))
    {
        return Err(
            "a spreadsheet changed the trade id or the order id; use the file as downloaded",
        );
    }
    let date = moment(date)
        .filter(|day| day.time() == NaiveTime::MIN)
        .ok_or("the date is not written like 2026-03-16; use the file as downloaded")?
        .date();
    let time = if at.is_empty() {
        None
    } else {
        let at = moment(at).ok_or(
            "the execution time is not written like 2026-03-16T10:15:00; use the file as downloaded",
        )?;
        if at.date() != date {
            return Err("the trade date and the execution time are of different days");
        }
        Some(at.time())
    };
    let symbol = symbol.to_ascii_uppercase();
    // An exchange may use a number again on another day.
    let mut id = format!("{exchange}-{date}-{order_id}-{trade_id}");
    if trade_id.is_empty() {
        let at = time.map_or_else(String::new, |time| time.to_string());
        id += &format!("{symbol}-{side_name}-{quantity}-{price}-{at}");
    }
    Ok(Trade {
        id,
        date,
        time,
        side,
        isin: isin.to_string(),
        name: share_name(&symbol),
        symbol: format!("{symbol}.{}", if exchange == "NSE" { "NS" } else { "BO" }),
        exchange,
        quantity,
        price,
        value,
        currency: "INR".to_string(),
        charges: None,
    })
}

/// A day or a time as text, or as the number of days a spreadsheet counts since 30 December 1899.
fn moment(text: &str) -> Option<NaiveDateTime> {
    if let Ok(day) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        return Some(day.and_time(NaiveTime::MIN));
    }
    for form in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M:%S"] {
        if let Ok(at) = NaiveDateTime::parse_from_str(text, form) {
            return Some(at);
        }
    }
    // Only days from 1990 on, so that a year or a time alone is not taken for one.
    let days = number(text)
        .filter(|days| (Decimal::from(32_874)..Decimal::from(109_575)).contains(days))?;
    let seconds = (days.fract() * Decimal::from(86_400)).round().to_i64()?;
    NaiveDate::from_ymd_opt(1899, 12, 30)?
        .checked_add_days(Days::new(days.trunc().to_u64()?))?
        .and_time(NaiveTime::MIN)
        .checked_add_signed(TimeDelta::try_seconds(seconds)?)
}

#[cfg(test)]
#[path = "zerodha_tests.rs"]
mod tests;
