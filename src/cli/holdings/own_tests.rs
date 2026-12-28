use super::super::table::parse;
use super::super::table::tests::xlsx;
use super::*;
use chrono::NaiveDate;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::{BTreeMap, BTreeSet};
use stockwise_types::Side;

fn read_holdings(text: &str) -> Result<HoldingsFile, String> {
    holdings(&parse(text.as_bytes()).unwrap())
}

fn read_trades(text: &str) -> Result<TradesFile, String> {
    trades(&parse(text.as_bytes()).unwrap(), &BTreeMap::new())
}

fn read_trades_with(text: &str, known: &[(&str, &str)]) -> Result<TradesFile, String> {
    let known = known
        .iter()
        .map(|(isin, symbol)| (isin.to_string(), symbol.to_string()))
        .collect();
    trades(&parse(text.as_bytes()).unwrap(), &known)
}

#[test]
fn holdings_reads_symbol_or_isin_with_grouped_numbers_bom_crlf_and_blank_rows() {
    // Hand check:
    //   100 * 2410.50 = 241050.00
    //   10  * 250.25  =   2502.50
    //   5   * 1234.56 =   6172.80
    //   total cost    = 249725.30
    let text = "\u{feff}\r\n isin , symbol , quantity , average_price \r\n\
                INE021A01026, ASIANPAINT.NS , 100 ,\"2,410.50\"\r\n\
                \r\n\
                ,NSE:NIFTYBEES,10,250.25\r\n\
                INE000A00005,,5,\"1,234.56\"\r\n\
                ,  ,  ,  \r\n\
                INE000A00013,M&M-UP,\"1,23,456\",10.00\r\n";
    let file = read_holdings(text).unwrap();
    assert_eq!(file.as_of, None);
    let got: Vec<_> = file
        .held
        .iter()
        .map(|h| {
            (
                h.isin.as_str(),
                h.symbol.as_deref(),
                h.quantity,
                h.average_price,
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            (
                "INE021A01026",
                Some("ASIANPAINT.NS"),
                dec!(100),
                Some(dec!(2410.5))
            ),
            ("", Some("NIFTYBEES.NS"), dec!(10), Some(dec!(250.25))),
            ("INE000A00005", None, dec!(5), Some(dec!(1234.56))),
            ("INE000A00013", Some("M&M-UP"), dec!(123456), Some(dec!(10))),
        ]
    );
    let first_three_cost: Decimal = file.held[..3]
        .iter()
        .map(|h| h.quantity * h.average_price.unwrap())
        .sum();
    assert_eq!(first_three_cost, dec!(249725.30));
    assert!(file.notes.is_empty());
}

#[test]
fn holdings_reads_symbol_only_and_isin_only_headers() {
    let by_symbol = read_holdings("symbol,quantity,average_price\nTCS.BO,4,3500.75\n").unwrap();
    assert_eq!(by_symbol.held[0].symbol.as_deref(), Some("TCS.BO"));
    assert_eq!(by_symbol.held[0].isin, "");
    assert_eq!(by_symbol.held[0].quantity, dec!(4));
    assert_eq!(by_symbol.held[0].average_price, Some(dec!(3500.75)));

    let by_isin = read_holdings("isin,quantity,average_price\nINE021A01026,2,2400\n").unwrap();
    assert_eq!(by_isin.held[0].isin, "INE021A01026");
    assert_eq!(by_isin.held[0].symbol, None);
}

#[test]
fn holdings_refuses_missing_doubled_and_unknown_columns_with_line_numbers() {
    // Missing required column
    let err = read_holdings("symbol,quantity\nTCS.NS,1\n").unwrap_err();
    assert!(
        err.contains("row 1") && err.contains("average_price"),
        "{err}"
    );

    let err = read_holdings("quantity,average_price\n1,10\n").unwrap_err();
    assert!(
        err.contains("row 1") && err.contains("isin") && err.contains("symbol"),
        "{err}"
    );

    // Doubled column (case-insensitive)
    let err = read_holdings("\n symbol ,quantity,average_price,SYMBOL\nTCS.NS,1,10,TCS.NS\n")
        .unwrap_err();
    assert!(err.contains("row 2") && err.contains("symbol"), "{err}");

    // Unknown column: personal header text must not be echoed back.
    let err = read_holdings(
        "name,client_code,symbol,quantity,average_price\nA PERSON,ZZ9999,TCS.NS,1,10\n",
    )
    .unwrap_err();
    assert!(err.contains("row 1") && err.contains("column 1"), "{err}");
    assert!(!err.contains("PERSON") && !err.contains("ZZ9999"), "{err}");
    assert!(!err.contains("client_code"), "{err}");

    // Empty file
    let err = read_holdings("\u{feff}\r\n  \r\n").unwrap_err();
    assert!(err.contains("empty"), "{err}");

    // Extra empty header cell (trailing comma)
    let err = read_holdings("symbol,quantity,average_price,\nTCS.NS,1,10,\n").unwrap_err();
    assert!(err.contains("row 1") && err.contains("column 4"), "{err}");
}

#[test]
fn holdings_refuses_unreadable_rows_and_duplicates_with_line_numbers() {
    let text = "isin,symbol,quantity,average_price\n\
                ,TCS.NS,10,3500\n\
                ,TCS,5,3500\n\
                INE021A0102,ASIANPAINT.NS,2,2400\n\
                ,,1,100\n\
                ,INFY.NS,0,1500\n\
                ,WIPRO.NS,1,-10\n\
                ,HCL.NS,\"1,23\",100\n\
                ,SBIN.NS,1,\"₹500\"\n\
                ,TCS.NS,3,3600\n\
                ,LT.NS,1,2000,extra\n";
    let err = read_holdings(text).unwrap_err();
    for line in [3, 4, 5, 6, 7, 8, 9, 10, 11] {
        assert!(
            err.contains(&format!("row {line}: ")),
            "missing row {line}: {err}"
        );
    }
    assert!(!err.contains("row 2: "), "{err}");

    let dup_isin = "isin,quantity,average_price\nINE021A01026,1,10\nINE021A01026,2,20\n";
    let err = read_holdings(dup_isin).unwrap_err();
    assert!(err.contains("row 3: ") && err.contains("ISIN"), "{err}");
}

#[test]
fn holdings_refuses_multiple_non_empty_sheets() {
    let one = parse(&xlsx(&[
        &["symbol", "quantity", "average_price"],
        &["TCS.NS", "1", "10"],
    ]))
    .unwrap();
    assert_eq!(holdings(&one).unwrap().held.len(), 1);
    let two = vec![one[0].clone(), one[0].clone()];
    let err = holdings(&two).unwrap_err();
    assert!(err.contains("one sheet"), "{err}");
}

#[test]
fn trades_reads_all_columns_uses_charges_as_written_and_leaves_blanks_unknown() {
    // Hand check:
    //   row 2: buy  10   * 1234.50 = 12345.00, charges = 12.75
    //   row 3: sell  3   * 1300.00 =  3900.00, charges = 0 (explicit zero, not None)
    //   row 4: buy   2.5 *  200.20 =   500.50, charges = None (blank)
    let text = "\u{feff}date,side,quantity,price,symbol,isin,charges,exchange,id\r\n\
                2026-03-16,buy,10,\"1,234.50\",ASIANPAINT,INE021A01026,12.75,NSE,ORD-1\r\n\
                \r\n\
                2026-03-17, SELL ,3,1300.00,ASIANPAINT.BO,,0.00,BSE,ORD-2\r\n\
                2026-03-18,Buy,2.5,200.20,TCS.NS,,,NSE,ORD-3\r\n";
    let file = read_trades(text).unwrap();
    assert_eq!(file.trades.len(), 3);
    assert!(file.not_done.is_empty() && file.other_segments.is_empty());

    let t0 = &file.trades[0];
    assert_eq!(t0.date, NaiveDate::from_ymd_opt(2026, 3, 16).unwrap());
    assert_eq!(t0.time, None);
    assert_eq!(t0.side, Side::Buy);
    assert_eq!(t0.symbol, "ASIANPAINT.NS");
    assert_eq!(t0.exchange, "NSE");
    assert_eq!(t0.isin, "INE021A01026");
    assert_eq!(t0.quantity, dec!(10));
    assert_eq!(t0.price, dec!(1234.5));
    assert_eq!(t0.value, dec!(12345));
    assert_eq!(t0.charges, Some(dec!(12.75)));
    assert_eq!(t0.currency, "INR");
    assert_eq!(t0.id, "id:ORD-1");

    let t1 = &file.trades[1];
    assert_eq!(t1.side, Side::Sell);
    assert_eq!(t1.symbol, "ASIANPAINT.BO");
    assert_eq!(t1.exchange, "BSE");
    assert_eq!(t1.value, dec!(3900));
    assert_eq!(t1.charges, Some(Decimal::ZERO));

    let t2 = &file.trades[2];
    assert_eq!(t2.symbol, "TCS.NS");
    assert_eq!(t2.value, dec!(500.5));
    assert_eq!(t2.charges, None);
}

#[test]
fn trades_uses_known_symbol_when_only_isin_is_given_and_refuses_unknown_isin() {
    let text = "date,side,quantity,price,isin,exchange\n\
                2026-03-16,buy,5,100,INE021A01026,BSE\n";
    let err = read_trades(text).unwrap_err();
    assert!(
        err.contains("row 2: ") && err.contains("INE021A01026"),
        "{err}"
    );
    assert!(err.contains("--match"), "{err}");

    let file = read_trades_with(text, &[("INE021A01026", "ASIANPAINT.NS")]).unwrap();
    assert_eq!(file.trades[0].symbol, "ASIANPAINT.NS");
    assert_eq!(file.trades[0].exchange, "BSE");

    let no_ex = "date,side,quantity,price,isin\n2026-03-16,buy,5,100,INE021A01026\n";
    let file = read_trades_with(no_ex, &[("INE021A01026", "TCS.BO")]).unwrap();
    assert_eq!(file.trades[0].symbol, "TCS.BO");
    assert_eq!(file.trades[0].exchange, "BSE");
}

#[test]
fn trades_accepts_only_yyyy_mm_dd_and_refuses_ambiguous_or_other_dates() {
    let base = "date,side,quantity,price,symbol\nDATE,buy,1,100,TCS.NS\n";
    assert!(read_trades(&base.replace("DATE", "2026-03-04")).is_ok());
    for bad in [
        "03/04/2026",
        "04-03-2026",
        "16-03-2026",
        "2026/03/04",
        "2026-3-4",
        "2026-03-04T10:15:00",
        "46097",
        "2026-02-30",
        "2026-13-01",
        "",
    ] {
        let err = read_trades(&base.replace("DATE", bad)).unwrap_err();
        assert!(
            err.contains("row 2: ") && err.contains("YYYY-MM-DD"),
            "{bad}: {err}"
        );
    }
}

#[test]
fn trades_refuses_bad_columns_and_bad_rows_with_line_numbers() {
    // Missing required column
    let err = read_trades("date,side,quantity,symbol\n2026-03-16,buy,1,TCS.NS\n").unwrap_err();
    assert!(err.contains("row 1") && err.contains("price"), "{err}");

    let err = read_trades("date,side,quantity,price\n2026-03-16,buy,1,100\n").unwrap_err();
    assert!(
        err.contains("row 1") && err.contains("isin") && err.contains("symbol"),
        "{err}"
    );

    // Doubled column
    let err =
        read_trades("date,side,quantity,price,symbol,Price\n2026-03-16,buy,1,100,TCS.NS,100\n")
            .unwrap_err();
    assert!(err.contains("row 1") && err.contains("price"), "{err}");

    // Unknown column (never echoes personal data)
    let err = read_trades(
        "date,side,quantity,price,symbol,name,client_code\n\
         2026-03-16,buy,1,100,TCS.NS,A PERSON,ZZ0000\n",
    )
    .unwrap_err();
    assert!(err.contains("row 1") && err.contains("column 6"), "{err}");
    assert!(!err.contains("PERSON") && !err.contains("ZZ0000"), "{err}");

    // Bad rows
    let text = "date,side,quantity,price,symbol,charges,exchange,id\n\
                2026-03-16,hold,1,100,TCS.NS,0,NSE,1\n\
                2026-03-16,buy,0,100,TCS.NS,0,NSE,2\n\
                2026-03-16,buy,1,-100,TCS.NS,0,NSE,3\n\
                2026-03-16,buy,1,100,TCS,0,,4\n\
                2026-03-16,buy,1,100,TCS.NS,0,BSE,5\n\
                2026-03-16,buy,1,100,TCS.NS,0,MCX,6\n\
                2026-03-16,buy,1,100,TCS.NS,-1,NSE,7\n\
                2026-03-16,buy,1,100,TCS.NS,NA,NSE,8\n\
                2026-03-16,buy,1,100,TCS.NS,0,NSE,1.1E+15\n\
                2026-03-16,buy,1,100,TCS.NS,0,NSE,9,extra\n";
    let err = read_trades(text).unwrap_err();
    for line in 2..=11 {
        assert!(
            err.contains(&format!("row {line}: ")),
            "missing row {line}: {err}"
        );
    }

    // Unquoted comma in number shifts columns and is refused with line number
    let unquoted = "date,side,quantity,price,symbol\n2026-03-16,buy,10,1,234.50,TCS.NS\n";
    let err = read_trades(unquoted).unwrap_err();
    assert!(err.contains("row 2: "), "{err}");

    // Duplicate explicit id
    let dup_id = "date,side,quantity,price,symbol,id\n\
                  2026-03-16,buy,1,100,TCS.NS,SAME\n\
                  2026-03-16,buy,2,100,TCS.NS,SAME\n";
    let err = read_trades(dup_id).unwrap_err();
    assert!(err.contains("row 3: ") && err.contains("twice"), "{err}");

    // Bad number formats
    for bad_num in ["1,23", "1.234,50", "1,,234", "1 234", "1.1E+5", ".5", "5."] {
        let row =
            format!("date,side,quantity,price,symbol\n2026-03-16,buy,1,\"{bad_num}\",TCS.NS\n");
        let err = read_trades(&row).unwrap_err();
        assert!(err.contains("row 2: "), "{bad_num}: {err}");
    }
}

#[test]
fn equal_rows_without_id_are_two_trades_and_mix_cleanly_with_ids() {
    let head = "date,side,quantity,price,symbol,charges,id\n";
    let same = "2026-03-16,buy,5,100.00,TCS.NS,10,\n";
    let same_diff_fmt = "2026-03-16,buy,5.0,100,TCS.NS,10.00,\n";
    let with_id = "2026-03-16,buy,5,100.00,TCS.NS,10,EXT-1\n";
    let other_charge = "2026-03-16,buy,5,100.00,TCS.NS,12,\n";

    // Two equal rows without id (even with different decimal formatting) are two trades.
    let first = read_trades(&format!(
        "{head}{same}{same_diff_fmt}{with_id}{other_charge}"
    ))
    .unwrap();
    assert_eq!(first.trades.len(), 4);
    let ids: BTreeSet<&str> = first.trades.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(ids.len(), 4);

    // Loading the same rows again (even in a different order) yields the exact same IDs.
    let again = read_trades(&format!(
        "{head}{other_charge}{same}{with_id}{same_diff_fmt}"
    ))
    .unwrap();
    let again_ids: BTreeSet<&str> = again.trades.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(again_ids, ids);

    // Explicit id cannot collide with generated ids for equal rows without id.
    assert!(first.trades.iter().any(|t| t.id == "id:EXT-1"));
    assert!(
        first
            .trades
            .iter()
            .filter(|t| t.id.starts_with("row:"))
            .count()
            == 3
    );
}

#[test]
fn reloading_same_isin_file_after_symbol_change_adds_nothing() {
    use super::super::trades::merge;

    // With explicit exchange column and without it: the resolved symbol must not enter the id.
    for (text, old_sym, new_sym) in [
        (
            "date,side,quantity,price,isin,exchange\n2026-03-16,buy,5,100,INE021A01026,NSE\n",
            "OLDNAME.NS",
            "NEWNAME.NS",
        ),
        (
            "date,side,quantity,price,isin\n2026-03-16,buy,5,100,INE021A01026\n",
            "OLDNAME.NS",
            "NEWNAME.BO",
        ),
    ] {
        let first_known = BTreeMap::from([("INE021A01026".to_string(), old_sym.to_string())]);
        let second_known = BTreeMap::from([("INE021A01026".to_string(), new_sym.to_string())]);
        let first = trades(&parse(text.as_bytes()).unwrap(), &first_known).unwrap();
        let saved = merge(&[], first.trades, &first_known).unwrap().all;

        let second = trades(&parse(text.as_bytes()).unwrap(), &second_known).unwrap();
        let merged = merge(&saved, second.trades, &second_known).unwrap();
        assert_eq!(merged.added, 0, "{text}");
        assert_eq!(merged.all.len(), 1, "{text}");
        assert_eq!(merged.all[0].symbol, new_sym, "{text}");
    }
}

#[test]
fn reloading_same_file_with_charges_added_updates_instead_of_doubling() {
    use super::super::trades::merge;

    let known = BTreeMap::new();
    let without = "date,side,quantity,price,symbol,charges\n2026-03-16,buy,5,100.00,TCS.NS,\n";
    let with = "date,side,quantity,price,symbol,charges\n2026-03-16,buy,5,100.00,TCS.NS,12.50\n";

    let first = trades(&parse(without.as_bytes()).unwrap(), &known).unwrap();
    let saved = merge(&[], first.trades, &known).unwrap().all;
    assert_eq!(saved[0].charges, None);

    let second = trades(&parse(with.as_bytes()).unwrap(), &known).unwrap();
    let merged = merge(&saved, second.trades, &known).unwrap();
    assert_eq!(merged.added, 0);
    assert_eq!(merged.all.len(), 1);
    assert_eq!(merged.all[0].charges, Some(dec!(12.5)));

    // Same check for an ISIN-only row.
    let known = BTreeMap::from([("INE021A01026".to_string(), "ASIANPAINT.NS".to_string())]);
    let without_isin =
        "date,side,quantity,price,isin,charges\n2026-03-16,buy,5,100,INE021A01026,\n";
    let with_isin =
        "date,side,quantity,price,isin,charges\n2026-03-16,buy,5,100,INE021A01026,15.25\n";
    let first = trades(&parse(without_isin.as_bytes()).unwrap(), &known).unwrap();
    let saved = merge(&[], first.trades, &known).unwrap().all;
    let second = trades(&parse(with_isin.as_bytes()).unwrap(), &known).unwrap();
    let merged = merge(&saved, second.trades, &known).unwrap();
    assert_eq!(merged.added, 0);
    assert_eq!(merged.all.len(), 1);
    assert_eq!(merged.all[0].charges, Some(dec!(15.25)));
}
