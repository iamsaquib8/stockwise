//! A broker-neutral CSV format for shares and dated trades, defined and documented by StockWise.

use super::groww::{Held, HoldingsFile, TradesFile, is_isin, plain, refused, share_name};
use super::table::Row;
use super::trades::Trade;
use chrono::NaiveDate;
use rust_decimal::Decimal;
use std::collections::{BTreeMap, BTreeSet};
use stockwise_types::Side;

const HOLDINGS_COLUMNS: &[&str] = &["isin", "symbol", "quantity", "average_price"];
const TRADES_COLUMNS: &[&str] = &[
    "date", "side", "quantity", "price", "isin", "symbol", "charges", "exchange", "id",
];

fn is_blank(row: &Row) -> bool {
    row.cells.iter().all(|cell| cell.trim().is_empty())
}

/// Return the single non-empty sheet, or refuse empty or multi-sheet files.
fn single_sheet(tables: &[Vec<Row>]) -> Result<&[Row], String> {
    let mut non_empty = tables
        .iter()
        .map(Vec::as_slice)
        .filter(|rows| rows.iter().any(|row| !is_blank(row)));
    let Some(sheet) = non_empty.next() else {
        return Err("the file is empty".into());
    };
    if non_empty.next().is_some() {
        return Err("the CSV format accepts only one sheet with data".into());
    }
    Ok(sheet)
}

struct Header<'a> {
    columns: BTreeMap<&'static str, usize>,
    len: usize,
    rows: &'a [Row],
}

/// Read the first non-empty row as the header, refusing unknown, doubled, or missing columns.
/// Unknown header text is never echoed in errors because it may hold personal data.
fn parse_header<'a>(
    sheet: &'a [Row],
    allowed: &'static [&'static str],
    required: &[&'static str],
) -> Result<Header<'a>, String> {
    let Some(pos) = sheet.iter().position(|row| !is_blank(row)) else {
        return Err("the file is empty".into());
    };
    let row = &sheet[pos];
    let mut columns = BTreeMap::new();
    let mut bad = Vec::new();
    for idx in 0..row.cells.len() {
        let lower = row.cell(idx).to_ascii_lowercase();
        let Some(&canonical) = allowed.iter().find(|&&name| name == lower) else {
            bad.push((
                row.number,
                format!("column {} is not part of the CSV format", idx + 1),
            ));
            continue;
        };
        if columns.insert(canonical, idx).is_some() {
            bad.push((
                row.number,
                format!("column `{canonical}` appears more than once"),
            ));
        }
    }
    for &name in required {
        if !columns.contains_key(name) {
            bad.push((row.number, format!("missing required column `{name}`")));
        }
    }
    if !columns.contains_key("isin") && !columns.contains_key("symbol") {
        bad.push((
            row.number,
            "missing required column `isin` or `symbol`".into(),
        ));
    }
    if !bad.is_empty() {
        return Err(err_refused(&bad));
    }
    Ok(Header {
        columns,
        len: row.cells.len(),
        rows: &sheet[pos + 1..],
    })
}

fn err_refused(bad: &[(usize, String)]) -> String {
    let refs: Vec<(usize, &str)> = bad.iter().map(|(n, why)| (*n, why.as_str())).collect();
    refused(&refs)
}

fn cell<'a>(row: &'a Row, columns: &BTreeMap<&'static str, usize>, name: &str) -> &'a str {
    columns.get(name).map_or("", |&idx| row.cell(idx))
}

/// Strictly parse a non-negative decimal with optional valid Western or Indian digit grouping.
/// Currency symbols, signs, whitespace, scientific notation, and ambiguous grouping are refused.
fn strict_number(text: &str) -> Option<Decimal> {
    if text.is_empty() {
        return None;
    }
    let (int_part, frac_part) = match text.split_once('.') {
        Some((int, frac)) => {
            if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            (int, Some(frac))
        }
        None => (text, None),
    };
    if int_part.is_empty() {
        return None;
    }
    let valid_int = if int_part.contains(',') {
        let groups: Vec<&str> = int_part.split(',').collect();
        if groups
            .iter()
            .any(|g| g.is_empty() || !g.bytes().all(|b| b.is_ascii_digit()))
        {
            false
        } else {
            let last_ok = groups.last().is_some_and(|g| g.len() == 3);
            let middle = &groups[1..groups.len() - 1];
            let first = groups[0].len();
            let western = (1..=3).contains(&first) && middle.iter().all(|g| g.len() == 3);
            let indian = (1..=2).contains(&first) && middle.iter().all(|g| g.len() == 2);
            last_ok && (western || indian)
        }
    } else {
        int_part.bytes().all(|b| b.is_ascii_digit())
    };
    if !valid_int {
        return None;
    }
    let mut plain_num: String = int_part.chars().filter(|&c| c != ',').collect();
    if let Some(frac) = frac_part {
        plain_num.push('.');
        plain_num.push_str(frac);
    }
    Decimal::from_str_exact(&plain_num)
        .ok()
        .map(|d| d.normalize())
}

/// Strictly accept `YYYY-MM-DD` calendar dates only.
fn strict_date(text: &str) -> Option<NaiveDate> {
    let bytes = text.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    if !bytes
        .iter()
        .enumerate()
        .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
    {
        return None;
    }
    NaiveDate::parse_from_str(text, "%Y-%m-%d").ok()
}

enum ParsedSymbol {
    Qualified {
        symbol: String,
        exchange: &'static str,
    },
    Bare(String),
}

fn parse_symbol(raw: &str) -> Result<ParsedSymbol, String> {
    let upper = raw.to_ascii_uppercase();
    let qualified = [
        (upper.strip_suffix(".NS"), ".NS", "NSE"),
        (upper.strip_suffix(".BO"), ".BO", "BSE"),
        (upper.strip_prefix("NSE:"), ".NS", "NSE"),
        (upper.strip_prefix("BSE:"), ".BO", "BSE"),
    ];
    for (stem, suffix, exchange) in qualified {
        if let Some(stem) = stem {
            if !plain(stem, "&-_") {
                return Err("the symbol is not valid".into());
            }
            return Ok(ParsedSymbol::Qualified {
                symbol: format!("{stem}{suffix}"),
                exchange,
            });
        }
    }
    if plain(&upper, "&-_") {
        Ok(ParsedSymbol::Bare(upper))
    } else {
        Err("the symbol is not valid".into())
    }
}

fn stem(symbol: &str) -> &str {
    symbol
        .strip_suffix(".NS")
        .or_else(|| symbol.strip_suffix(".BO"))
        .unwrap_or(symbol)
}

/// Read holdings from StockWise's own CSV format.
pub(super) fn holdings(tables: &[Vec<Row>]) -> Result<HoldingsFile, String> {
    let sheet = single_sheet(tables)?;
    let header = parse_header(sheet, HOLDINGS_COLUMNS, &["quantity", "average_price"])?;
    let mut held = Vec::new();
    let mut bad = Vec::new();
    let mut seen_isins = BTreeSet::new();
    let mut seen_symbols = BTreeSet::new();
    for row in header.rows {
        if is_blank(row) {
            continue;
        }
        if row.cells.len() > header.len {
            bad.push((
                row.number,
                "the row has more columns than the header".into(),
            ));
            continue;
        }
        let isin = cell(row, &header.columns, "isin");
        let raw_symbol = cell(row, &header.columns, "symbol");
        let raw_qty = cell(row, &header.columns, "quantity");
        let raw_avg = cell(row, &header.columns, "average_price");
        match holding_row(isin, raw_symbol, raw_qty, raw_avg) {
            Ok(item) => {
                if !item.isin.is_empty() && !seen_isins.insert(item.isin.clone()) {
                    bad.push((row.number, "this ISIN is in the file twice".into()));
                    continue;
                }
                if let Some(symbol) = &item.symbol
                    && !seen_symbols.insert(symbol.clone())
                {
                    bad.push((row.number, "this symbol is in the file twice".into()));
                    continue;
                }
                held.push(item);
            }
            Err(why) => bad.push((row.number, why)),
        }
    }
    if bad.is_empty() {
        Ok(HoldingsFile {
            as_of: None,
            held,
            notes: Vec::new(),
        })
    } else {
        Err(err_refused(&bad))
    }
}

fn holding_row(isin: &str, raw_symbol: &str, raw_qty: &str, raw_avg: &str) -> Result<Held, String> {
    if !isin.is_empty() && !is_isin(isin) {
        return Err("the ISIN is not valid".into());
    }
    let symbol = if raw_symbol.is_empty() {
        if isin.is_empty() {
            return Err("each row needs an ISIN or a symbol".into());
        }
        None
    } else {
        match parse_symbol(raw_symbol)? {
            ParsedSymbol::Qualified { symbol, .. } => Some(symbol),
            ParsedSymbol::Bare(bare) => {
                if isin.is_empty() {
                    return Err(
                        "a symbol without an exchange (.NS, .BO, NSE:, BSE:) needs an ISIN".into(),
                    );
                }
                Some(bare)
            }
        }
    };
    let quantity = strict_number(raw_qty)
        .filter(|q| *q > Decimal::ZERO)
        .ok_or_else(|| "the quantity is not a positive number".to_string())?;
    let average_price = strict_number(raw_avg)
        .filter(|p| *p > Decimal::ZERO)
        .ok_or_else(|| "the average_price is not a positive number".to_string())?;
    let name = share_name(symbol.as_deref().unwrap_or(isin));
    Ok(Held {
        isin: isin.to_string(),
        name,
        symbol,
        quantity,
        average_price: Some(average_price),
        unsure: None,
    })
}

/// Read dated trades from StockWise's own CSV format.
pub(super) fn trades(
    tables: &[Vec<Row>],
    known: &BTreeMap<String, String>,
) -> Result<TradesFile, String> {
    let sheet = single_sheet(tables)?;
    let header = parse_header(
        sheet,
        TRADES_COLUMNS,
        &["date", "side", "quantity", "price"],
    )?;
    let mut out = Vec::new();
    let mut bad = Vec::new();
    let mut explicit_ids = BTreeSet::new();
    let mut without_id: BTreeMap<String, usize> = BTreeMap::new();
    for row in header.rows {
        if is_blank(row) {
            continue;
        }
        if row.cells.len() > header.len {
            bad.push((
                row.number,
                "the row has more columns than the header".into(),
            ));
            continue;
        }
        match trade_row(row, &header.columns, known) {
            Ok((mut trade, has_id)) => {
                if has_id {
                    if !explicit_ids.insert(trade.id.clone()) {
                        bad.push((row.number, "this id is in the file twice".into()));
                        continue;
                    }
                } else {
                    let count = without_id.entry(trade.id.clone()).or_default();
                    *count += 1;
                    trade.id = format!("{}|{count}", trade.id);
                }
                out.push(trade);
            }
            Err(why) => bad.push((row.number, why)),
        }
    }
    if bad.is_empty() {
        Ok(TradesFile {
            trades: out,
            not_done: BTreeMap::new(),
            other_segments: BTreeMap::new(),
        })
    } else {
        Err(err_refused(&bad))
    }
}

fn trade_row(
    row: &Row,
    columns: &BTreeMap<&'static str, usize>,
    known: &BTreeMap<String, String>,
) -> Result<(Trade, bool), String> {
    let raw_date = cell(row, columns, "date");
    let raw_side = cell(row, columns, "side");
    let raw_qty = cell(row, columns, "quantity");
    let raw_price = cell(row, columns, "price");
    let isin = cell(row, columns, "isin");
    let raw_symbol = cell(row, columns, "symbol");
    let raw_charges = cell(row, columns, "charges");
    let raw_exchange = cell(row, columns, "exchange");
    let raw_id = cell(row, columns, "id");

    let date = strict_date(raw_date)
        .ok_or_else(|| "the date must use YYYY-MM-DD (for example 2026-03-16)".to_string())?;
    let (side, side_name) = match raw_side.to_ascii_lowercase().as_str() {
        "buy" => (Side::Buy, "buy"),
        "sell" => (Side::Sell, "sell"),
        _ => return Err("the side is neither buy nor sell".into()),
    };
    let quantity = strict_number(raw_qty)
        .filter(|q| *q > Decimal::ZERO)
        .ok_or_else(|| "the quantity is not a positive number".to_string())?;
    let price = strict_number(raw_price)
        .filter(|p| *p > Decimal::ZERO)
        .ok_or_else(|| "the price is not a positive number".to_string())?;
    let value = quantity
        .checked_mul(price)
        .ok_or_else(|| "the value is out of range".to_string())?
        .normalize();
    let charges = if raw_charges.is_empty() {
        None
    } else {
        Some(
            strict_number(raw_charges)
                .ok_or_else(|| "the charges are not a number of zero or more".to_string())?,
        )
    };
    if !isin.is_empty() && !is_isin(isin) {
        return Err("the ISIN is not valid".into());
    }
    let col_exchange = if raw_exchange.is_empty() {
        None
    } else {
        match raw_exchange.to_ascii_uppercase().as_str() {
            "NSE" => Some("NSE"),
            "BSE" => Some("BSE"),
            _ => return Err("the exchange is neither NSE nor BSE".into()),
        }
    };
    let (symbol, exchange) = resolve_trade_symbol(raw_symbol, isin, col_exchange, known)?;
    let (id, has_id) = if raw_id.is_empty() {
        // Key only on what the file itself says (not resolved symbols or charges), so reloading
        // after a symbol change or after filling in charges updates the saved row instead of doubling it.
        let share_key = if !isin.is_empty() {
            format!("isin:{isin}")
        } else {
            format!("sym:{symbol}")
        };
        let file_exchange = if !isin.is_empty() {
            col_exchange.unwrap_or("")
        } else {
            exchange
        };
        (
            format!("row:{date}|{side_name}|{share_key}|{file_exchange}|{quantity}|{price}"),
            false,
        )
    } else {
        if !plain(raw_id, "-_") {
            return Err(
                "the id is not valid (use letters, digits, '-' or '_'); a spreadsheet may have changed it"
                    .into(),
            );
        }
        (format!("id:{raw_id}"), true)
    };
    let name = share_name(stem(&symbol));
    Ok((
        Trade {
            id,
            date,
            time: None,
            side,
            isin: isin.to_string(),
            symbol,
            name,
            exchange: exchange.to_string(),
            quantity,
            price,
            value,
            currency: "INR".to_string(),
            charges,
        },
        has_id,
    ))
}

fn resolve_trade_symbol(
    raw_symbol: &str,
    isin: &str,
    col_exchange: Option<&'static str>,
    known: &BTreeMap<String, String>,
) -> Result<(String, &'static str), String> {
    if raw_symbol.is_empty() {
        if isin.is_empty() {
            return Err("each row needs an ISIN or a symbol".into());
        }
        let Some(sym) = known.get(isin) else {
            return Err(format!(
                "unknown ISIN {isin}; run `stockwise holdings import` (with `--match {isin}=SYMBOL` if needed) first, or fill the symbol column"
            ));
        };
        let exchange = match col_exchange {
            Some(ex) => ex,
            None if sym.ends_with(".NS") => "NSE",
            None if sym.ends_with(".BO") => "BSE",
            None => {
                return Err(format!(
                    "cannot tell whether {sym} is traded on NSE or BSE; fill the exchange column"
                ));
            }
        };
        return Ok((sym.clone(), exchange));
    }
    match parse_symbol(raw_symbol)? {
        ParsedSymbol::Qualified {
            symbol,
            exchange: sym_ex,
        } => {
            if let Some(ex) = col_exchange
                && ex != sym_ex
            {
                return Err("the symbol's exchange does not match the exchange column".into());
            }
            Ok((symbol, sym_ex))
        }
        ParsedSymbol::Bare(bare) => {
            let Some(exchange) = col_exchange else {
                return Err(
                    "a symbol without an exchange (.NS, .BO, NSE:, BSE:) needs the exchange column (NSE or BSE)"
                        .into(),
                );
            };
            let suffix = if exchange == "NSE" { ".NS" } else { ".BO" };
            Ok((format!("{bare}{suffix}"), exchange))
        }
    }
}

#[cfg(test)]
#[path = "own_tests.rs"]
mod tests;
