//! Groww's files. Groww does not document their columns, so a file with others is refused.

use super::table::Row;
use chrono::NaiveDate;
use rust_decimal::Decimal;

/// A share in the holdings file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Held {
    pub isin: String,
    pub name: String,
    pub quantity: Decimal,
    /// `None` when the file has no cost, as for shares moved in from another broker.
    pub average_price: Option<Decimal>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct HoldingsFile {
    pub as_of: Option<NaiveDate>,
    pub held: Vec<Held>,
}

/// Lines above the table are looked at this far.
const PREAMBLE: usize = 40;

/// The lines above the first table that has all `columns`, where each column is, and the lines below.
type Found<'a, const N: usize> = (&'a [Row], [usize; N], &'a [Row]);

/// Other columns than the needed ones are ignored. `what` names the file for the error.
fn find<'a, const N: usize>(
    tables: &'a [Vec<Row>],
    columns: [&str; N],
    what: &str,
) -> Result<Found<'a, N>, String> {
    for rows in tables {
        for (i, row) in rows.iter().take(PREAMBLE).enumerate() {
            let places = columns.map(|column| {
                let cells = 0..row.cells.len();
                cells.filter(move |&c| row.cell(c).eq_ignore_ascii_case(column))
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
    Err(format!(
        "it is not Groww's {what}, or Groww changed it: no table has the columns {}",
        columns.join(", ")
    ))
}

/// `2,41,004.00` or `₹ 12.5`. A spreadsheet stores 0.1 as 0.10000000000000001, so digits past the
/// 15th are rounded away.
fn number(text: &str) -> Option<Decimal> {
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
fn share_name(text: &str) -> String {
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
fn refused(bad: &[(usize, &str)]) -> String {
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

/// The day in `Holdings statement for stocks as on 20-10-2026`.
fn as_on(preamble: &[Row]) -> Option<NaiveDate> {
    preamble.iter().flat_map(|row| &row.cells).find_map(|cell| {
        let (_, day) = cell.split_once(" as on ")?;
        NaiveDate::parse_from_str(day.trim(), "%d-%m-%Y").ok()
    })
}

/// Read the holdings file. Names and client codes above the table are not looked at.
pub(super) fn holdings(tables: &[Vec<Row>]) -> Result<HoldingsFile, String> {
    let (preamble, [name, isin, quantity, average], rows) =
        find(tables, HOLDINGS, "holdings file")?;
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
                    quantity,
                    average_price: (!cost.is_zero()).then_some(cost),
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
            as_of: as_on(preamble),
            held,
        })
    } else {
        Err(refused(&bad))
    }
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
    }
}
