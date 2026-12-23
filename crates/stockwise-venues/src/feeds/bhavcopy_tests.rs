use super::*;
use rust_decimal_macros::dec;
use std::io::Write;

fn day(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

/// A zip archive with these entries, compressed as the exchange does.
fn zip(entries: &[(&str, &str)]) -> Vec<u8> {
    let (mut out, mut directory) = (Vec::new(), Vec::new());
    for (name, text) in entries {
        let mut packer =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        packer.write_all(text.as_bytes()).unwrap();
        let data = packer.finish().unwrap();
        let mut crc = flate2::Crc::new();
        crc.update(text.as_bytes());
        let u32s = |n: usize| u32::try_from(n).unwrap().to_le_bytes();
        let u16s = |n: usize| u16::try_from(n).unwrap().to_le_bytes();
        let mut shared = Vec::new();
        shared.extend([20, 0, 0, 0, 8, 0, 0, 0, 0, 0]);
        shared.extend(crc.sum().to_le_bytes());
        shared.extend(u32s(data.len()));
        shared.extend(u32s(text.len()));
        shared.extend(u16s(name.len()));
        shared.extend([0, 0]);
        directory.extend(b"PK\x01\x02\x14\x00");
        directory.extend(&shared);
        directory.extend([0; 10]);
        directory.extend(u32s(out.len()));
        directory.extend(name.as_bytes());
        out.extend(b"PK\x03\x04");
        out.extend(&shared);
        out.extend(name.as_bytes());
        out.extend(data);
    }
    let start = out.len();
    let count = u16::try_from(entries.len()).unwrap().to_le_bytes();
    out.extend(&directory);
    out.extend(b"PK\x05\x06\0\0\0\0");
    out.extend(count);
    out.extend(count);
    out.extend(u32::try_from(directory.len()).unwrap().to_le_bytes());
    out.extend(u32::try_from(start).unwrap().to_le_bytes());
    out.extend([0, 0]);
    out
}

const NEW_HEADER: &str = "TradDt,BizDt,Sgmt,Src,FinInstrmTp,FinInstrmId,ISIN,TckrSymb,SctySrs,FinInstrmNm,OpnPric,HghPric,LwPric,ClsPric,LastPric,PrvsClsgPric,TtlTradgVol";

#[test]
fn addresses_follow_the_layout_of_the_day() {
    let old = DayFile::NseShares.path(day(2024, 7, 5));
    assert!(
        old.ends_with("/EQUITIES/2024/JUL/cm05JUL2024bhav.csv.zip"),
        "{old}"
    );
    let new = DayFile::NseShares.path(day(2024, 7, 8));
    assert!(
        new.ends_with("/BhavCopy_NSE_CM_0_0_0_20240708_F_0000.csv.zip"),
        "{new}"
    );
    let actions = DayFile::NseActions.path(day(2024, 10, 28));
    assert!(actions.ends_with("/PR281024.zip"), "{actions}");
}

#[test]
fn reads_both_nse_layouts_and_keeps_only_shares() {
    let old = zip(&[(
        "cm05JUL2024bhav.csv",
        "SYMBOL,SERIES,OPEN,HIGH,LOW,CLOSE,LAST,PREVCLOSE,TOTTRDQTY,TOTTRDVAL,TIMESTAMP,TOTALTRADES,ISIN,\n\
         ACME,BE,9,9,9,9,9,9,1,1,05-Jul-24,1,INE000000001,\n\
         ACME,EQ,100,110.5,99.95,105,105,98.7,2000,1,05-JUL-2024,1,INE000000001,\n\
         ACMEBOND,N1,1000,1000,1000,1000,1000,1000,5,1,05-JUL-2024,1,INE000000002,\n",
    )]);
    let parsed = parse_day(DayFile::NseShares, day(2024, 7, 5), &old).unwrap();
    assert_eq!(parsed.rows.len(), 1, "{:?}", parsed.rows);
    let row = &parsed.rows[0];
    assert_eq!(
        (row.open, row.low, row.prev_close),
        (dec!(100), dec!(99.95), dec!(98.7))
    );
    assert_eq!(row.volume, dec!(2000));
    assert!(
        parsed.bad_rows.is_empty(),
        "some old files write the year with two digits"
    );

    let new = zip(&[(
        "x.csv",
        &format!(
            "{NEW_HEADER}\n\
             2024-07-08,2024-07-08,CM,NSE,STK,1,I,ACME,EQ,\"ACME, LTD\",104.10,106.00,104.00,105.50,105,105.00,300\n\
             2024-07-08,2024-07-08,CM,NSE,STK,2,I,SMALL,SM,SMALL,10.00,10.00,10.00,10.00,10,10.00,0\n"
        ),
    )]);
    let parsed = parse_day(DayFile::NseShares, day(2024, 7, 8), &new).unwrap();
    assert_eq!(parsed.rows.len(), 2);
    assert_eq!(parsed.rows[0].close, dec!(105.50));
}

#[test]
fn bad_rows_are_counted_and_a_changed_layout_is_an_error() {
    let good = "2026-12-21,2026-12-21,CM,BSE,STK,500001,I,ACME,A,ACME,10,11,9,10,10,10,5\n";
    let text = format!(
        "{NEW_HEADER}\n{good}{good}\
         2026-12-21,2026-12-21,CM,BSE,STK,500002,I,HIGHLOW,A,X,10,9,11,10,10,10,5\n\
         2026-12-21,2026-12-21,CM,BSE,STK,500003,I,O K,XT,X,1,1,1,1,1,1,5\n"
    );
    let parsed = parse_day(DayFile::BseShares, day(2026, 12, 21), text.as_bytes()).unwrap();
    assert_eq!(
        (parsed.rows.len(), parsed.bad_rows),
        (2, vec!["HIGHLOW".to_string()])
    );
    assert_eq!(parsed.rows[0].code, "500001");
    assert_eq!(parsed.rows[1].symbol, "OK");
    for body in [
        // Another day's file, and renamed columns.
        text.replace("2026-12-21", "2026-12-18"),
        text.replace("ClsPric", "Close"),
    ] {
        assert!(parse_day(DayFile::BseShares, day(2026, 12, 21), body.as_bytes()).is_err());
    }
}

#[test]
fn index_file_gives_the_previous_close_and_allows_no_volume() {
    let text = "Index Name,Index Date,Open Index Value,High Index Value,Low Index Value,Closing Index Value,Points Change,Change(%),Volume\n\
                Nifty 50,21-12-2026,25730.15,25761.15,25532.85,25562.55,-166.0,-.65,320977090\n\
                India VIX,21-12-2026,11.5,11.7,10.7,11.4,-0.1,-.9,-\n";
    let parsed = parse_day(DayFile::NseIndices, day(2026, 12, 21), text.as_bytes()).unwrap();
    assert_eq!(parsed.rows[1].prev_close, dec!(25728.55));
    assert_eq!(parsed.rows[0].volume, dec!(0));
}

#[test]
fn index_file_may_write_its_date_with_slashes() {
    let text = |date| {
        format!(
            "Index Name,Index Date,Open Index Value,High Index Value,Low Index Value,Closing Index Value,Points Change,Change(%),Volume\n\
             CNX Nifty,{date},8000,8035,7990,8030,75.5,.95,1000\n"
        )
    };
    let parse = |text: String| parse_day(DayFile::NseIndices, day(2014, 9, 1), text.as_bytes());
    assert_eq!(parse(text("01/09/2014")).unwrap().rows[0].close, dec!(8030));
    assert!(parse(text("09/01/2014")).is_err(), "the day comes first");
}

#[test]
fn damaged_archives_are_refused() {
    let good = zip(&[("An.txt", "news"), ("Bc010124.csv", "hello hello hello")]);
    assert_eq!(
        unzip(&good, |n| n.starts_with("Bc")).unwrap(),
        b"hello hello hello"
    );
    assert!(unzip(&good, |n| n == "missing").is_err());
    let mut wrong_crc = good.clone();
    let at = wrong_crc
        .windows(4)
        .rposition(|w| w == b"PK\x01\x02")
        .unwrap();
    wrong_crc[at + 16] ^= 1;
    assert!(unzip(&wrong_crc, |n| n.starts_with("Bc")).is_err());
    for len in 0..good.len() {
        let _ = unzip(&good[..len], |_| true);
    }
}

#[test]
fn purposes_become_exact_ratios() {
    let effects = |text| -> Vec<ActionEffect> {
        let found = super::effects(text).into_iter();
        found.map(|(_, effect)| effect).collect()
    };
    let factor = |num, den| vec![ActionEffect::Factor { num, den }];
    for (text, want) in [
        ("BONUS 1:1", factor(dec!(1), dec!(2))),
        ("BONUS 1:3", factor(dec!(3), dec!(4))),
        ("BONUS 3:1", factor(dec!(1), dec!(4))),
        ("FVSPLT FRM RS 10 TO RE 1", factor(dec!(1), dec!(10))),
        ("FV SPLT FRM RS 5 TO RE 1", factor(dec!(1), dec!(5))),
        ("FV SPLT FRM RS10 TO RS5", factor(dec!(5), dec!(10))),
        ("FV SPLT FRM RS10TO RS2", factor(dec!(2), dec!(10))),
        (
            "FV SPLT2503.61TO250.361",
            factor(dec!(250.361), dec!(2503.61)),
        ),
        ("CNSLDATNRE1 TO RS10", factor(dec!(10), dec!(1))),
        ("AGM/DIV-RS25/SPLDIV-RS20", vec![]),
        ("INTDIV - RS 2.50 PER SH", vec![]),
        ("ANNUAL GENERAL MEETING", vec![]),
    ] {
        assert_eq!(effects(text), want, "{text}");
    }
    // Both at once: 1000 becomes 1000 / 3 / 2.
    for text in ["BON 2:1/FVSPLIT RS2TORE1", "BONUS2:1/FVSPLIT2TO1"] {
        let both = [factor(dec!(1), dec!(3)), factor(dec!(1), dec!(2))].concat();
        assert_eq!(effects(text), both, "{text}");
    }
    // Not a share bonus, no ratio, or cut inside the last number: never a guess.
    for text in [
        "BONUS NCRPS 4:1",
        "SCH AGMT-BONUS DEBT1:1",
        "RIGHT1:50PRTLYPD AND WRNT",
        "FACE VALUE SPLIT",
        "DIV-RS 12.50 / BONUS 1:10",
        "FV SPLT FRM RS 100 TO RS 1",
        "RIGHTS 1:15 @ PRE RS 1247",
        "MERGER/DEMERGER",
        "FVSPLT FROM RS 10 TO RS 2.4",
    ] {
        assert_eq!(effects(text), vec![ActionEffect::Unknown(text.into())]);
    }
}

#[test]
fn an_action_listed_for_two_series_counts_once() {
    let text = "SERIES,SYMBOL,SECURITY,RECORD_DT,BC_STRT_DT,BC_END_DT,EX_DT,ND_STRT_DT,ND_END_DT,PURPOSE\n\
                BE,ACME,Acme,28/10/2024, , ,28/10/2024, , ,BONUS 1:1                \n\
                EQ,ACME,Acme,28/10/2024, , ,28/10/2024, , ,BONUS 1:1                \n\
                N1,ACME,Acme bond,28/10/2024, , ,28/10/2024, , ,BONUS 1:1                \n\
                EQ,OTHER,Other, ,23/10/2024,30/10/2024,22/10/2024, , ,EGM                      \n";
    let actions = parse_actions(day(2024, 10, 28), text.as_bytes()).unwrap();
    assert_eq!(actions.len(), 1, "{actions:?}");
    assert_eq!(actions[0].ex_date, day(2024, 10, 28));
}

#[test]
fn a_split_is_never_missed_over_the_way_its_date_is_written() {
    let list = |date: &str| {
        format!(
            "SERIES,SYMBOL,SECURITY,RECORD_DT,BC_STRT_DT,BC_END_DT,EX_DT,ND_STRT_DT,ND_END_DT,PURPOSE\n\
             EQ,ACME,Acme,28/10/2024, , ,{date}, , ,BONUS 1:1\n"
        )
    };
    let listed = day(2024, 10, 25);
    let short = parse_actions(listed, list("28/10/24").as_bytes()).unwrap();
    assert_eq!(short[0].ex_date, day(2024, 10, 28));
    let iso = parse_actions(listed, list("2024-10-28").as_bytes()).unwrap();
    assert_eq!(iso[0].ex_date, day(2024, 10, 28));
    for date in ["", "soon"] {
        let undated = parse_actions(listed, list(date).as_bytes()).unwrap();
        assert_eq!(undated.len(), 1);
        assert_eq!((undated[0].kind, undated[0].ex_date), (UNDATED, listed));
        let unknown = ActionEffect::Unknown("BONUS 1:1".into());
        assert_eq!(undated[0].effect, unknown);
    }
}
