use super::super::table::parse;
use super::super::table::tests::xlsx;
use super::*;
use rust_decimal_macros::dec;

/// Made up, in the layout of the tradebook as CSV. The first two lines are one order.
pub const BOOK: &str = "\
symbol,isin,trade_date,exchange,segment,series,trade_type,auction,quantity,price,trade_id,order_id,order_execution_time
ASIANPAINT,INE021A01026,2026-03-16,NSE,EQ,EQ,buy,false,6.000000,2410.050000,70000001,1100000000000001,2026-03-16T10:15:00
ASIANPAINT,INE021A01026,2026-03-16,NSE,EQ,EQ,buy,false,4.000000,2410.100000,70000002,1100000000000001,2026-03-16T10:15:01
M&M-UP,INE000A00005,2026-03-17,BSE,EQ,A,sell,false,3.000000,10.500000,70000001,1200000000000001,2026-03-17T14:31:09
";

fn book(text: &str) -> Result<TradesFile, String> {
    trades(&parse(text.as_bytes()).unwrap())
}

fn sheet(rows: &[Vec<&str>]) -> Vec<Vec<Row>> {
    let rows: Vec<&[&str]> = rows.iter().map(Vec::as_slice).collect();
    parse(&xlsx(&rows)).unwrap()
}

#[test]
fn the_tradebook_gives_every_trade_of_an_order() {
    let file = book(BOOK).unwrap();
    let seen: Vec<_> = file
        .trades
        .iter()
        .map(|t| (t.symbol.as_str(), t.side, t.quantity, t.price, t.value))
        .collect();
    assert_eq!(
        seen,
        [
            (
                "ASIANPAINT.NS",
                Side::Buy,
                dec!(6),
                dec!(2410.05),
                dec!(14460.3)
            ),
            (
                "ASIANPAINT.NS",
                Side::Buy,
                dec!(4),
                dec!(2410.1),
                dec!(9640.4)
            ),
            ("M&M-UP.BO", Side::Sell, dec!(3), dec!(10.5), dec!(31.5)),
        ]
    );
    let first = &file.trades[0];
    assert_eq!(first.date, NaiveDate::from_ymd_opt(2026, 3, 16).unwrap());
    assert_eq!(first.time, NaiveTime::from_hms_opt(10, 15, 0));
    assert_eq!((first.name.as_str(), first.charges), ("ASIANPAINT", None));
    // The same trade id on another exchange and day is another trade.
    assert_ne!(first.id, file.trades[2].id);
    assert!(file.other_segments.is_empty() && file.not_done.is_empty());
}

#[test]
fn the_spreadsheet_with_its_own_headings_and_dates_as_numbers_gives_the_same() {
    // Its table starts in the second column, below the client code. 46097 is 16 March 2026.
    let mut rows = vec![
        vec!["", "Client ID", "ZZ0000"],
        vec![],
        vec!["", "Tradebook for Equity from 2026-03-01 to 2026-03-31"],
        vec![
            "",
            "Symbol",
            "ISIN",
            "Trade Date",
            "Exchange",
            "Segment",
            "Series",
            "Trade Type",
            "Auction",
            "Quantity",
            "Price",
            "Trade ID",
            "Order ID",
            "Order Execution Time",
        ],
    ];
    for line in BOOK.lines().skip(1) {
        let mut cells = vec![""];
        cells.extend(line.split(','));
        rows.push(cells);
    }
    assert_eq!(trades(&sheet(&rows)).unwrap(), book(BOOK).unwrap());

    rows[4][3] = "46097";
    rows[4][13] = "46097.427083333336";
    rows[5][3] = "2026-03-16 00:00:00";
    rows[5][13] = "2026-03-16 10:15:01";
    assert_eq!(trades(&sheet(&rows)).unwrap(), book(BOOK).unwrap());
}

#[test]
fn trades_without_an_id_are_told_apart_and_get_the_same_ids_again() {
    let bare = BOOK
        .replace(",70000001,1100000000000001,", ",,,")
        .replace(",70000002,1100000000000001,", ",,,")
        .replace(",2026-03-16T10:15:00", ",")
        .replace(",2026-03-16T10:15:01", ",");
    // The first line once more: two equal parts of one order.
    let line = bare.lines().nth(1).unwrap().to_string();
    let twice = book(&format!("{bare}{line}\n")).unwrap();
    let ids: BTreeSet<&str> = twice.trades.iter().map(|t| t.id.as_str()).collect();
    assert_eq!((twice.trades.len(), ids.len()), (4, 4));
    assert_eq!(twice.trades[0].time, None);
    // Another file that starts later or has other days gives the same ids for the same day.
    let head = bare.lines().next().unwrap();
    let other = book(&format!("{head}\n{line}\n{line}\n")).unwrap();
    assert!(other.trades.iter().all(|t| ids.contains(t.id.as_str())));
}

#[test]
fn other_segments_are_left_out_and_counted() {
    let head = BOOK.lines().next().unwrap();
    let text = format!(
        "{BOOK}\
         NIFTY26MARFUT,,2026-03-16,NSE,FO,,buy,false,50,22000,1,1,2026-03-16T10:15:00\n\
         NIFTY26MAR22000CE,,2026-03-16,NSE,FO,,sell,false,50,100,2,2,2026-03-16T10:15:00\n\
         USDINR26MARFUT,,2026-03-16,NSE,CDS,,buy,false,1,85,3,3,2026-03-16T10:15:00\n\
         MADE UP FUND - DIRECT,INF000A00001,2026-03-16,BSE,MF,,buy,false,1.234,85,,x y,\n"
    );
    let file = book(&text).unwrap();
    assert_eq!(file.trades, book(BOOK).unwrap().trades);
    let counts = [("CDS", 1), ("FO", 2), ("MF", 1)];
    assert_eq!(
        file.other_segments,
        counts.map(|(name, n)| (name.to_string(), n)).into()
    );
    // What cannot be a segment is refused and not printed.
    let shifted = text.replace(",NSE,CDS,", ",NSE,ABCDE1234F,");
    let err = book(&shifted).unwrap_err();
    assert!(err.contains("segment") && !err.contains("ABCDE"), "{err}");
    // A file with nothing else is no error.
    let only = book(&format!("{head}\n{}\n", text.lines().nth(4).unwrap())).unwrap();
    assert!(only.trades.is_empty());
}

#[test]
fn a_trade_that_cannot_be_read_with_certainty_refuses_the_file() {
    for (from, to, why) in [
        ("INE021A01026", "", "ISIN is missing"),
        ("INE021A01026", "INE021A0102", "ISIN is not valid"),
        ("ASIANPAINT", "A B;C", "symbol"),
        ("2026-03-16,NSE", "16-03-2026,NSE", "date"),
        ("2026-03-16,NSE", "2026,NSE", "date"),
        ("2026-03-16,NSE", ",NSE", "date"),
        ("2026-03-16,NSE", "46097.5,NSE", "date"),
        ("2026-03-16,NSE", "2026-03-17,NSE", "different days"),
        ("2026-03-16T10:15:00", "10:15", "execution time"),
        (",NSE,EQ", ",MCX,EQ", "exchange"),
        (",NSE,EQ", ",NSE,", "segment"),
        (",buy,", ",hold,", "buy nor sell"),
        ("6.000000", "-6", "quantity"),
        ("6.000000", "", "quantity"),
        ("2410.050000", "0", "price"),
        ("70000001", "7.0E+7", "trade id"),
        ("1100000000000001", "1.1E+15", "order id"),
    ] {
        assert!(BOOK.contains(from), "{from}");
        let err = book(&BOOK.replacen(from, to, 1)).unwrap_err();
        assert!(err.contains("row 2: ") && err.contains(why), "{to}: {err}");
        assert!(!err.contains("row 3"), "{err}");
    }
    let line = BOOK.lines().nth(1).unwrap();
    let err = book(&format!("{BOOK}{line}\n")).unwrap_err();
    assert!(err.contains("row 5: ") && err.contains("twice"), "{err}");
}

#[test]
fn a_tradebook_with_a_missing_or_doubled_column_is_refused() {
    for column in TRADES {
        let name = column.to_ascii_lowercase().replace(' ', "_");
        let (head, rows) = BOOK.split_once('\n').unwrap();
        let named = |new: &str| {
            let head: Vec<&str> = head
                .split(',')
                .map(|c| if c == name { new } else { c })
                .collect();
            format!("ZZ0000\n{}\n{rows}", head.join(","))
        };
        let err = book(&named("other")).unwrap_err();
        assert!(
            err.contains("Zerodha's tradebook") && err.contains(column),
            "{err}"
        );
        let err = book(&named(&name).replacen("series", column, 1)).unwrap_err();
        assert!(err.contains("row 2") && err.contains(column), "{err}");
        assert!(!err.contains("ZZ0000"), "{err}");
    }
}

const HEAD: &str = "Symbol,ISIN,Sector,Quantity Available,Quantity Discrepant,Quantity Long Term,\
Quantity Pledged (Margin),Quantity Pledged (Loan),Average Price,Previous Closing Price,Unrealized P&L,Unrealized P&L Pct.";

/// Made up, in the layout of the sheet with the shares.
fn shares(rows: &str) -> String {
    format!(
        "Client ID,ZZ0000\n\nEquity Holdings Statement as on 2026-12-24\n\nSummary\n\n\
         Invested Value,241004\n\n{HEAD}\n{rows}"
    )
}

const ROWS: &str = "\
ASIANPAINT,INE021A01026,PAINTS,100,0,40,0,0,2410.0399999999999,2617.6,20756,8.6
TATAPOWER,INE000A00013,POWER,60,0,60,30,10,250,300,3000,20
ODD,INE000A00021,OTHER,5,2,0,0,0,10,12,10,20
GIFT,INE000A00039,OTHER,5,0,0,0,0,0,12,60,0
SOLD,INE000A00047,OTHER,0,0,0,0,0,10,12,0,0
Total,,,170,2,100,30,10,,,,
";

fn read(text: &str) -> Result<HoldingsFile, String> {
    holdings(&parse(text.as_bytes()).unwrap())
}

#[test]
fn the_holdings_file_gives_shares_and_names_what_is_not_certain() {
    let file = read(&shares(ROWS)).unwrap();
    assert_eq!(file.as_of, NaiveDate::from_ymd_opt(2026, 12, 24));
    let held: Vec<_> = file
        .held
        .iter()
        .map(|h| {
            (
                h.name.as_str(),
                h.quantity,
                h.average_price,
                h.unsure.is_some(),
            )
        })
        .collect();
    assert_eq!(
        held,
        [
            ("ASIANPAINT", dec!(100), Some(dec!(2410.04)), false),
            ("TATAPOWER", dec!(100), Some(dec!(250)), false),
            ("ODD", dec!(5), Some(dec!(10)), true),
            ("GIFT", dec!(5), None, false),
        ]
    );
    assert_eq!(file.held[0].symbol.as_deref(), Some("ASIANPAINT"));
    let [note] = file.notes.as_slice() else {
        panic!("{:?}", file.notes)
    };
    assert!(
        note.contains("TATAPOWER: 100") && note.contains("40 are pledged"),
        "{note}"
    );
}

#[test]
fn mutual_funds_are_counted_once_whatever_the_order_of_the_sheets() {
    let table = |text: &str| parse(text.as_bytes()).unwrap().remove(0);
    let funds = table(
        "Client ID,ZZ0000\nMutual Funds Holdings Statement as on 2026-12-24\n\
         Symbol,ISIN,Instrument Type,Quantity Available,Quantity Discrepant,Quantity Pledged (Margin),\
         Quantity Pledged (Loan),Average Price\n\
         FUND ONE,INF000A00001,EQUITY,10.5,0,0,0,20\nFUND TWO,INF000A00019,DEBT,1,0,0,0,20\n",
    );
    let combined = |kind: &str| {
        table(&format!(
            "{kind},{HEAD}\nEquity,ASIANPAINT,INE021A01026,PAINTS,100,0,40,0,0,2410,2617,20,8\n\
             Mutual Fund,FUND ONE,INF000A00001,,10,0,0,0,0,20,20,0,0\n"
        ))
    };
    let shares = table(&shares(ROWS));
    for tables in [
        [shares.clone(), funds.clone(), combined("Asset Type")],
        [combined("Instrument Type"), funds.clone(), shares],
    ] {
        let file = holdings(&tables).unwrap();
        assert_eq!(file.held.len(), 4);
        assert_eq!(file.notes.last().unwrap(), "Left out: 2 mutual funds");
    }
    // Without the sheet of the shares nothing is taken from the others.
    let err = holdings(&[funds, combined("Asset Type")]).unwrap_err();
    assert!(err.contains("Zerodha's holdings file"), "{err}");
}

#[test]
fn a_holdings_file_that_cannot_be_read_with_certainty_is_refused() {
    for (from, to, why) in [
        ("INE021A01026", "", "ISIN"),
        ("ASIANPAINT", "", "symbol"),
        ("PAINTS,100,0", "PAINTS,ten,0", "quantity"),
        ("PAINTS,100,0", "PAINTS,-100,0", "quantity"),
        ("PAINTS,100,0", "PAINTS,100,", "quantity"),
        ("2410.0399999999999", "NA", "average price"),
        ("2410.0399999999999", "", "average price"),
    ] {
        let text = shares(ROWS).replacen(from, to, 1);
        let err = read(&text).unwrap_err();
        assert!(err.contains("row 10: ") && err.contains(why), "{to}: {err}");
        assert!(!err.contains("ZZ0000"), "{err}");
    }
    let twice = shares(ROWS).replace("INE000A00013", "INE021A01026");
    let err = read(&twice).unwrap_err();
    assert!(err.contains("row 11: ") && err.contains("twice"), "{err}");
    for column in HOLDINGS {
        let missing = shares(ROWS).replacen(&format!("{column},"), "Other,", 1);
        assert!(read(&missing).unwrap_err().contains(column), "{column}");
        let doubled = shares(ROWS).replacen("Quantity Long Term", column, 1);
        assert!(
            read(&doubled).unwrap_err().contains("more than once"),
            "{column}"
        );
    }
}
