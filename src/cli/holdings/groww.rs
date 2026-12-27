//! Groww's files. Groww does not document their columns, so a file with others is refused.
//!
//! What the files of all brokers share is here too.

use super::Broker;
use super::table::Row;
use super::trades::Trade;
use chrono::{NaiveDate, NaiveDateTime};
use rust_decimal::Decimal;
use std::collections::{BTreeMap, BTreeSet};
use stockwise_types::Side;

/// A share in the holdings file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Held {
    pub isin: String,
    /// The symbol where the file has no name.
    pub name: String,
    /// The symbol without an exchange, if the file has one.
    pub symbol: Option<String>,
    pub quantity: Decimal,
    /// `None` when the file has no cost, as for shares moved in from another broker.
    pub average_price: Option<Decimal>,
    /// Why the quantity is not certain. Such a share is left out.
    pub unsure: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct HoldingsFile {
    pub as_of: Option<NaiveDate>,
    pub held: Vec<Held>,
    /// What to tell the user about the file.
    pub notes: Vec<String>,
}

/// Lines above the table are looked at this far.
pub(super) const PREAMBLE: usize = 40;

/// The lines above the first table that has all `columns`, where each column is, and the lines below.
pub(super) type Found<'a, const N: usize> = (&'a [Row], [usize; N], &'a [Row]);

/// Other columns than the needed ones are ignored. `trade_id` is the column `Trade ID`. `broker` and `what` name
/// the file for the error.
pub(super) fn find<'a, const N: usize>(
    tables: &'a [Vec<Row>],
    columns: [&str; N],
    broker: Broker,
    what: &str,
) -> Result<Found<'a, N>, String> {
    for rows in tables {
        for (i, row) in rows.iter().take(PREAMBLE).enumerate() {
            let places = columns.map(|column| {
                let cells = 0..row.cells.len();
                cells.filter(move |&c| row.cell(c).replace('_', " ").eq_ignore_ascii_case(column))
            });
            let places = places.map(Iterator::collect::<Vec<_>>);
            if places.iter().any(Vec::is_empty) {
                continue;
            }
            if let Some(twice) = places.iter().position(|at| at.len() > 1) {
                return Err(format!(
                    "row {} has the column {} more than once",
                    row.number, columns[twice]
                ));
            }
            return Ok((&rows[..i], places.map(|at| at[0]), &rows[i + 1..]));
        }
    }
    let broker = broker.name();
    Err(format!(
        "it is not {broker}'s {what}, or {broker} changed it: no table has the columns {}",
        columns.join(", ")
    ))
}

/// `2,41,004.00` or `₹ 12.5`. A spreadsheet stores 0.1 as 0.10000000000000001, so digits past the
/// 15th are rounded away.
pub(super) fn number(text: &str) -> Option<Decimal> {
    let plain: String = text
        .chars()
        .filter(|c| !matches!(c, ',' | '₹') && !c.is_whitespace())
        .collect();
    let value: Decimal = plain
        .parse()
        .or_else(|_| Decimal::from_scientific(&plain))
        .ok()?;
    value.round_sf(15).map(|v| v.normalize())
}

/// The name of a share, without line breaks and other control characters: it is printed and saved.
pub(super) fn share_name(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

pub(super) fn is_isin(text: &str) -> bool {
    text.len() == 12
        && text.bytes().take(2).all(|b| b.is_ascii_uppercase())
        && text
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        && text.ends_with(|c: char| c.is_ascii_digit())
}

/// `rows` that cannot be read, by number. The values are not repeated: the file has personal data.
pub(super) fn refused(bad: &[(usize, &str)]) -> String {
    const SHOWN: usize = 10;
    let mut text = "nothing was loaded, because these rows cannot be read:".to_string();
    for (number, why) in bad.iter().take(SHOWN) {
        text += &format!("\n  row {number}: {why}");
    }
    if bad.len() > SHOWN {
        text += &format!("\n  and {} more", bad.len() - SHOWN);
    }
    text
}

const HOLDINGS: [&str; 4] = ["Stock Name", "ISIN", "Quantity", "Average buy price"];

/// Whether `text` is there and has only ASCII letters, digits and `others`.
pub(super) fn plain(text: &str, others: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || others.contains(c))
}

/// The day, written in `form`, in `Holdings statement for stocks as on 20-10-2026`.
pub(super) fn as_on(preamble: &[Row], form: &str) -> Option<NaiveDate> {
    preamble.iter().flat_map(|row| &row.cells).find_map(|cell| {
        let (_, day) = cell.split_once(" as on ")?;
        NaiveDate::parse_from_str(day.trim(), form).ok()
    })
}

/// Read the holdings file. Names and client codes above the table are not looked at.
pub(super) fn holdings(tables: &[Vec<Row>]) -> Result<HoldingsFile, String> {
    let (preamble, [name, isin, quantity, average], rows) =
        find(tables, HOLDINGS, Broker::Groww, "holdings file")?;
    let (mut held, mut bad): (Vec<Held>, _) = (Vec::new(), Vec::new());
    for row in rows {
        let (id, count, cost) = (row.cell(isin), row.cell(quantity), row.cell(average));
        // Blank lines, notes under the table, and the line that adds it all up.
        if [id, count, cost].iter().all(|cell| cell.is_empty())
            || (id.is_empty() && row.cell(name).to_ascii_lowercase().starts_with("total"))
        {
            continue;
        }
        let count = number(count);
        // Sold shares, and the `NA` line Groww adds.
        if count == Some(Decimal::ZERO) {
            continue;
        }
        let cost = match cost {
            "" | "-" | "NA" => Some(Decimal::ZERO),
            cost => number(cost),
        };
        let why = match (count, cost) {
            _ if !is_isin(id) => "the ISIN is missing or not valid",
            _ if held.iter().any(|h| h.isin == id) => "this ISIN is in the file twice",
            (Some(quantity), Some(cost)) if quantity > Decimal::ZERO && cost >= Decimal::ZERO => {
                held.push(Held {
                    isin: id.to_string(),
                    name: share_name(row.cell(name)),
                    symbol: None,
                    quantity,
                    average_price: (!cost.is_zero()).then_some(cost),
                    unsure: None,
                });
                continue;
            }
            (Some(quantity), _) if quantity > Decimal::ZERO => {
                "the average buy price is not a positive number"
            }
            _ => "the quantity is not a positive number",
        };
        bad.push((row.number, why));
    }
    if bad.is_empty() {
        Ok(HoldingsFile {
            as_of: as_on(preamble, "%d-%m-%Y"),
            held,
            notes: Vec::new(),
        })
    } else {
        Err(refused(&bad))
    }
}

const TRADES: [&str; 10] = [
    "Stock name",
    "Symbol",
    "ISIN",
    "Type",
    "Quantity",
    "Value",
    "Exchange",
    "Exchange Order Id",
    "Execution date and time",
    "Order status",
];

#[derive(Debug, PartialEq, Eq)]
pub(super) struct TradesFile {
    pub trades: Vec<Trade>,
    /// Orders that were not carried out, by what the file calls that.
    pub not_done: BTreeMap<String, usize>,
    /// Trades in something else than shares, by the segment the file names.
    pub other_segments: BTreeMap<String, usize>,
}

/// Read the "Stocks Order History" file. One line is one order; the file has no price and no charges.
pub(super) fn trades(tables: &[Vec<Row>]) -> Result<TradesFile, String> {
    let (_, at, rows) = find(
        tables,
        TRADES,
        Broker::Groww,
        "\"Stocks Order History\" file",
    )?;
    let (mut trades, mut bad) = (Vec::<Trade>::new(), Vec::new());
    let (mut not_done, mut ids) = (BTreeMap::new(), BTreeSet::new());
    for row in rows {
        let cells = at.map(|column| row.cell(column));
        // Blank lines and notes under the table.
        if cells[1..].iter().all(|cell| cell.is_empty()) {
            continue;
        }
        let status = cells[9].to_ascii_lowercase();
        if ["cancelled", "rejected", "failed"].contains(&status.as_str()) {
            *not_done.entry(status).or_default() += 1;
            continue;
        }
        match trade(cells) {
            Ok(trade) if ids.insert(trade.id.clone()) => trades.push(trade),
            Ok(_) => bad.push((row.number, "this order is in the file twice")),
            Err(why) => bad.push((row.number, why)),
        }
    }
    if bad.is_empty() {
        Ok(TradesFile {
            trades,
            not_done,
            other_segments: BTreeMap::new(),
        })
    } else {
        Err(refused(&bad))
    }
}

fn trade(cells: [&str; 10]) -> Result<Trade, &'static str> {
    let [
        name,
        symbol,
        isin,
        side,
        quantity,
        value,
        exchange,
        order,
        at,
        status,
    ] = cells;
    if !status.eq_ignore_ascii_case("executed") {
        return Err("the order status is not one StockWise knows");
    }
    if !is_isin(isin) {
        return Err("the ISIN is missing or not valid; only shares are read");
    }
    if !plain(symbol, "&-_") {
        return Err("the symbol is missing or not valid");
    }
    let side = match side.to_ascii_lowercase().as_str() {
        "buy" => Side::Buy,
        "sell" => Side::Sell,
        _ => return Err("the type is neither BUY nor SELL"),
    };
    let positive = |text| number(text).filter(|n| *n > Decimal::ZERO);
    let quantity = positive(quantity).ok_or("the quantity is not a positive number")?;
    let value = positive(value).ok_or("the value is not a positive number")?;
    let price = value
        .checked_div(quantity)
        .ok_or("the value is out of range")?;
    let exchange = exchange.to_ascii_uppercase();
    if !["NSE", "BSE"].contains(&exchange.as_str()) {
        return Err("the exchange is neither NSE nor BSE");
    }
    // A spreadsheet that takes the number for an amount shows it as 1.1E+15, and digits are lost.
    let order = order.strip_suffix(".0").unwrap_or(order);
    if !plain(order, "-") {
        return Err(
            "the exchange order id is missing, or a spreadsheet changed it; use the file as downloaded",
        );
    }
    let at = NaiveDateTime::parse_from_str(at, "%d-%m-%Y %I:%M %p").map_err(
        |_| "the date is not written like 13-11-2026 02:31 PM; use the file as downloaded",
    )?;
    Ok(Trade {
        // An exchange may use a number again on another day.
        id: format!("{exchange}-{}-{order}", at.date()),
        date: at.date(),
        time: Some(at.time()),
        side,
        isin: isin.to_string(),
        symbol: format!(
            "{}.{}",
            symbol.to_ascii_uppercase(),
            if exchange == "NSE" { "NS" } else { "BO" }
        ),
        name: share_name(name),
        exchange,
        quantity,
        price: price.round_dp(4).normalize(),
        value,
        currency: "INR".to_string(),
        charges: None,
    })
}

#[cfg(test)]
mod tests {
    use super::super::table::parse;
    use super::super::table::tests::xlsx;
    use super::*;
    use rust_decimal_macros::dec;

    /// Made up, in the layout of Groww's file.
    pub const FILE: &str = "\
Name,A PERSON,,,,,,
Unique Client Code,0000000000,,,,,,
,,,,,,,
Holdings statement for stocks as on 20-10-2026,,,,,,,
,,,,,,,
Summary,,,,,,,
Invested Value,\"2,43,509.00\",,,,,,
,,,,,,,
Stock Name,ISIN,Quantity,Average buy price,Buy value,Closing price,Closing value,Unrealised P&L
ASIAN PAINTS LIMITED,INE021A01026,100,\"2,410.04\",\"2,41,004.00\",2617.6,\"2,61,760.00\",\"20,756.00\"
NA,NA,0,0,0,0,0,0
NIPPON INDIA ETF NIFTY BEES,INF204KB14I2,10,250.5,2505,270,2700,195
MOVED IN LIMITED,INE000A00005,5,0,0,10,50,50
SOLD LIMITED,INE000A00013,0,12,0,10,0,0
,,,,,,,
Total,,115,,\"2,43,509.00\",,,
This is a computer generated statement.,,,,,,,
";

    fn read(text: &str) -> Result<HoldingsFile, String> {
        holdings(&parse(text.as_bytes()).unwrap())
    }

    #[test]
    fn the_holdings_file_gives_shares_and_its_date() {
        let file = read(FILE).unwrap();
        assert_eq!(file.as_of, NaiveDate::from_ymd_opt(2026, 10, 20));
        let held: Vec<_> = file
            .held
            .iter()
            .map(|h| (h.isin.as_str(), h.quantity, h.average_price))
            .collect();
        assert_eq!(
            held,
            [
                ("INE021A01026", dec!(100), Some(dec!(2410.04))),
                ("INF204KB14I2", dec!(10), Some(dec!(250.5))),
                ("INE000A00005", dec!(5), None),
            ]
        );
        assert_eq!(file.held[0].name, "ASIAN PAINTS LIMITED");
    }

    #[test]
    fn the_spreadsheet_gives_the_same_as_the_csv_file() {
        let tables = parse(FILE.as_bytes()).unwrap();
        let rows: Vec<Vec<&str>> = tables[0]
            .iter()
            .map(|row| row.cells.iter().map(String::as_str).collect())
            .collect();
        let rows: Vec<&[&str]> = rows.iter().map(Vec::as_slice).collect();
        let sheet = holdings(&parse(&xlsx(&rows)).unwrap()).unwrap();
        assert_eq!(sheet, read(FILE).unwrap());
    }

    #[test]
    fn numbers_are_exact_and_lose_only_what_a_spreadsheet_added() {
        for (text, want) in [
            ("2,41,004.00", Some(dec!(241004))),
            ("₹ 12.50", Some(dec!(12.5))),
            ("2410.0399999999999", Some(dec!(2410.04))),
            ("1.2E3", Some(dec!(1200))),
            ("-3", Some(dec!(-3))),
            ("NA", None),
            ("", None),
            ("1.2.3", None),
        ] {
            assert_eq!(number(text), want, "{text}");
        }
    }

    #[test]
    fn unreadable_rows_are_named_by_number_and_nothing_personal_is_repeated() {
        let bad = FILE
            .replace("INF204KB14I2,10,", "INF204KB14I2,ten,")
            .replace("INE000A00005", "INE021A01026")
            .replace("INE021A01026,100", "INE021A0102,100");
        let err = read(&bad).unwrap_err();
        for row in ["row 10: ", "row 12: "] {
            assert!(err.contains(row), "{err}");
        }
        assert!(!err.contains("PERSON") && !err.contains("0000000000"));
        let twice = FILE.replace("INE000A00005", "INE021A01026");
        assert!(read(&twice).unwrap_err().contains("row 13: "));
        let negative = FILE.replace(",10,250.5,", ",10,-250.5,");
        assert!(read(&negative).unwrap_err().contains("row 12: "));
    }

    #[test]
    fn another_layout_is_refused_with_the_columns_that_are_needed() {
        let err = read("Name,A PERSON\nSymbol,ISIN,Qty\nX,INE021A01026,5\n").unwrap_err();
        assert!(err.contains("Average buy price"), "{err}");
        assert!(!err.contains("PERSON"), "{err}");
    }

    /// Made up, in the layout of Groww's "Stocks Order History".
    pub const ORDERS: &str = "\
Name,A PERSON,,,,,,,,
Unique Client Code,0000000000,,,,,,,,
,,,,,,,,,
Order history for stocks from 01-01-2026 to 31-03-2026 ,,,,,,,,,
,,,,,,,,,
Stock name,Symbol,ISIN,Type,Quantity,Value,Exchange,Exchange Order Id,Execution date and time,Order status
ASIAN PAINTS LIMITED,ASIANPAINT,INE021A01026,BUY,10.0,\"24,100.50\",NSE,1100000000000001,16-03-2026 10:15 AM,Executed
ASIAN PAINTS LIMITED,ASIANPAINT,INE021A01026,SELL,3,7300,BSE,1100000000000001,17-03-2026 02:31 PM,Executed
MADE UP LIMITED,M&M-UP,INE000A00005,BUY,5,50,NSE,1100000000000003,17-03-2026 02:32 PM,Cancelled
";

    fn orders(text: &str) -> Result<TradesFile, String> {
        trades(&parse(text.as_bytes()).unwrap())
    }

    #[test]
    fn the_order_history_gives_dated_trades_and_says_that_charges_are_unknown() {
        let file = orders(ORDERS).unwrap();
        assert_eq!(file.trades.len(), 2);
        let first = &file.trades[0];
        assert_eq!(first.date, NaiveDate::from_ymd_opt(2026, 3, 16).unwrap());
        assert_eq!(first.time, chrono::NaiveTime::from_hms_opt(10, 15, 0));
        assert_eq!((first.side, first.quantity), (Side::Buy, dec!(10)));
        assert_eq!((first.value, first.price), (dec!(24100.5), dec!(2410.05)));
        assert_eq!(
            (first.symbol.as_str(), first.charges),
            ("ASIANPAINT.NS", None)
        );
        let second = &file.trades[1];
        assert_eq!((second.side, second.price), (Side::Sell, dec!(2433.3333)));
        assert_eq!(second.time, chrono::NaiveTime::from_hms_opt(14, 31, 0));
        assert_eq!(second.symbol, "ASIANPAINT.BO");
        // The same number on another exchange and day is another order.
        assert_ne!(first.id, second.id);
        assert_eq!(
            file.not_done,
            BTreeMap::from([("cancelled".to_string(), 1)])
        );
    }

    #[test]
    fn an_order_that_cannot_be_read_with_certainty_refuses_the_file() {
        for (from, to, why) in [
            ("16-03-2026 10:15 AM", "3/16/2026 10:15", "date"),
            ("16-03-2026 10:15 AM", "46097.42", "date"),
            ("16-03-2026 10:15 AM", "", "date"),
            (",BUY,10.0", ",HOLD,10.0", "BUY nor SELL"),
            (",10.0,", ",-10,", "quantity"),
            ("\"24,100.50\"", "", "value"),
            (
                ",NSE,1100000000000001,",
                ",MCX,1100000000000001,",
                "exchange",
            ),
            (",NSE,1100000000000001,", ",NSE,1.1E+15,", "order id"),
            (
                "16-03-2026 10:15 AM,Executed",
                "16-03-2026 10:15 AM,Pending",
                "status",
            ),
            ("ASIANPAINT,INE021A01026,BUY", "NIFTY26MARFUT,,BUY", "ISIN"),
            (
                "ASIANPAINT,INE021A01026,BUY",
                "A B;C,INE021A01026,BUY",
                "symbol",
            ),
        ] {
            assert!(ORDERS.contains(from), "{from}");
            let err = orders(&ORDERS.replacen(from, to, 1)).unwrap_err();
            assert!(err.contains("row 7: ") && err.contains(why), "{err}");
            assert!(!err.contains("PERSON"), "{err}");
        }
        let line = ORDERS.lines().nth(6).unwrap();
        let err = orders(&format!("{ORDERS}{line}\n")).unwrap_err();
        assert!(err.contains("row 10: ") && err.contains("twice"), "{err}");
        assert!(orders(FILE).unwrap_err().contains("Stocks Order History"));
        assert!(read(ORDERS).unwrap_err().contains("Average buy price"));
    }

    #[test]
    fn a_needed_column_that_is_there_twice_is_refused_and_an_extra_one_is_not() {
        let twice = "Stock Name,ISIN,Quantity,Average buy price,QUANTITY\nX,INE021A01026,5,10,50\n";
        let err = read(&format!("A PERSON\n{twice}")).unwrap_err();
        assert!(err.contains("row 2") && err.contains("Quantity"), "{err}");
        assert!(!err.contains("PERSON"), "{err}");
        let extra = "Stock Name,New,ISIN,Quantity,New,Average buy price\nX,1,INE021A01026,5,2,10\n";
        assert_eq!(read(extra).unwrap().held[0].quantity, dec!(5));
    }

    #[test]
    fn control_characters_in_a_share_name_are_dropped() {
        let name = "\"ASIAN\u{1b}[31m\nPAINTS\t LIMITED\"";
        let held = read(&FILE.replace("ASIAN PAINTS LIMITED", name))
            .unwrap()
            .held;
        assert_eq!(held[0].name, "ASIAN[31mPAINTS LIMITED");
        let file = orders(&ORDERS.replacen("ASIAN PAINTS LIMITED", name, 1)).unwrap();
        assert_eq!(file.trades[0].name, "ASIAN[31mPAINTS LIMITED");
    }
}
