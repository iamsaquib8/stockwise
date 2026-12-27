//! Made-up exchanges on which shares split and change their symbols.

use super::tests::{TempVault, day, zip};
use super::*;

/// A row of one day: symbol, BSE number, ISIN, price.
type Row = (&'static str, &'static str, &'static str, Decimal);

/// ISINs of three companies. The second one of the first is from after its split.
const ACME: &str = "INE111A01011";
const ACME_SPLIT: &str = "INE111A01029";
const OTHER: &str = "INE222B01019";
const THIRD: &str = "INE333C01017";

const HEADER: &str = "TradDt,FinInstrmId,ISIN,TckrSymb,SctySrs,OpnPric,HghPric,LwPric,ClsPric,PrvsClsgPric,TtlTradgVol";

/// The weekdays from 2 February to 30 April 2026.
fn sessions() -> Vec<NaiveDate> {
    let all = day("2026-02-02").iter_days();
    all.take_while(|d| *d <= day("2026-04-30"))
        .filter(|d| !is_weekend(*d))
        .collect()
}

/// Save the files of every session, so that nothing is left to download. `lists` has the first day of a
/// notice, its ex-date, the symbol and the purpose; it is in every list from then to the ex-date.
fn world(
    name: &str,
    nse: impl Fn(NaiveDate) -> Vec<Row>,
    bse: impl Fn(NaiveDate) -> Vec<Row>,
    lists: &[(&str, &str, &str, &str)],
) -> TempVault {
    let vault = TempVault::new(name);
    let store = Store::new(&vault.1);
    let text = |rows: Vec<Row>, d: NaiveDate, group: &str| {
        let mut text = format!("{HEADER}\n");
        for (symbol, code, isin, price) in rows {
            text.push_str(&format!(
                "{d},{code},{isin},{symbol},{group},{price},{price},{price},{price},{price},100\n"
            ));
        }
        text
    };
    for d in sessions() {
        // Most prices stand still, which shows that no session is missing over a weekend.
        let with = |mut rows: Vec<Row>| {
            for symbol in ["FILLER", "FILLERA", "FILLERB", "FILLERC"] {
                rows.push((symbol, "", "INE999Z01011", dec!(10)));
            }
            rows
        };
        let body = zip("prices.csv", &text(with(nse(d)), d, "EQ"));
        store
            .write(&store.path(DayFile::NseShares, d), &body)
            .unwrap();
        let body = text(with(bse(d)), d, "A");
        store
            .write(&store.path(DayFile::BseShares, d), body.as_bytes())
            .unwrap();
        let mut list = "SERIES,SYMBOL,EX_DT,PURPOSE\n".to_string();
        for (from, ex, symbol, purpose) in lists {
            if (day(from)..=day(ex)).contains(&d) {
                list.push_str(&format!("EQ,{symbol},{ex},{purpose}\n"));
            }
        }
        store
            .write(&store.path(DayFile::NseActions, d), list.as_bytes())
            .unwrap();
    }
    vault
}

/// Load `symbol` as `vault pull` does, from an exchange that cannot be reached.
async fn read(vault: &Vault, source: Source, symbol: &str, from: &str, to: &str) -> Adjusted {
    let client = BhavcopyClient::with_base("http://127.0.0.1:1").unwrap();
    let id: InstrumentId = symbol.parse().unwrap();
    let wanted = Wanted::new(source, &id).unwrap();
    let days = (day(from), day(to));
    sync(&client, vault, source, Some(&wanted), days.0, days.1)
        .await
        .unwrap();
    if source == Source::Bse {
        load_nse_lists(&client, vault, days.0, days.1)
            .await
            .unwrap();
    }
    load_former(&client, vault, source, &wanted, days, true)
        .await
        .unwrap();
    let (from, to) = (day_ns(days.0), day_ns(days.1) + DAY_NS - 1);
    read_adjusted(vault, source, &wanted, &id, from, to).unwrap()
}

/// First day and number of the bars, and every price they have.
fn seen(got: &Adjusted) -> (NaiveDate, usize, BTreeSet<Decimal>) {
    let prices = got.bars.iter().map(|b| b.close.as_decimal().normalize());
    (
        date_of(got.bars[0].open_ts_ns),
        got.bars.len(),
        prices.collect(),
    )
}

fn since(d: NaiveDate, first: &str) -> bool {
    d >= day(first)
}

const SPLIT_DAY: &str = "2026-03-16";
const NEW_NAME: &str = "2026-03-16";
const LAST: &str = "2026-04-30";
const FIRST: &str = "2026-02-02";

/// 1000 until the split of 10 to 2, and 200 from then on.
fn split_row(d: NaiveDate, symbol: &'static str) -> Row {
    if since(d, SPLIT_DAY) {
        (symbol, "500001", ACME_SPLIT, dec!(200))
    } else {
        (symbol, "500001", ACME, dec!(1000))
    }
}

const FIVE: &str = "FVSPLT FRM RS 10 TO RS 2";

#[tokio::test]
async fn bse_prices_are_adjusted_with_the_ratios_of_nse() {
    // BSE writes the ticker in its own way, and NSE's ticker of that spelling is another company.
    let vault = world(
        "bse-split",
        |d| vec![split_row(d, "ACME"), ("ACMELTD", "", OTHER, dec!(50))],
        |d| vec![split_row(d, "ACMELTD")],
        &[
            ("2026-03-02", SPLIT_DAY, "ACME", FIVE),
            ("2026-04-01", "2026-04-08", "ACMELTD", "BONUS 1:1"),
        ],
    );
    for symbol in ["ACMELTD.BO", "500001.BO"] {
        let got = read(&vault.1, Source::Bse, symbol, FIRST, LAST).await;
        assert_eq!(
            seen(&got),
            (day(FIRST), sessions().len(), [dec!(200)].into()),
            "{symbol}"
        );
        assert_eq!(got.actions.len(), 1, "{symbol}: {:?}", got.actions);
        assert!(got.warnings.is_empty(), "{symbol}: {:?}", got.warnings);
        assert_eq!(got.bars[0].volume, dec!(500), "{symbol}");
    }
}

#[tokio::test]
async fn a_bse_split_that_nse_does_not_list_is_reported_and_not_guessed() {
    // Only on BSE, and once on both exchanges but missing from every list.
    for on_nse in [false, true] {
        let vault = world(
            "bse-unknown",
            |d| on_nse.then(|| split_row(d, "ACME")).into_iter().collect(),
            |d| vec![split_row(d, "ACME")],
            &[],
        );
        let got = read(&vault.1, Source::Bse, "ACME.BO", FIRST, LAST).await;
        assert_eq!(seen(&got).2, [dec!(200), dec!(1000)].into());
        let said = got.warnings.join("\n");
        assert!(said.contains(&format!("new ISIN on {SPLIT_DAY}")), "{said}");
        assert!(said.contains("the open does not fit"), "{said}");
        assert_eq!(said.contains("do not have this share"), !on_nse, "{said}");
    }
}

#[tokio::test]
async fn bse_prices_without_the_lists_of_nse_say_so() {
    let both = |d| vec![split_row(d, "ACME")];
    let lists = [("2026-03-02", SPLIT_DAY, "ACME", FIVE)];
    // How many prices the share has when `lose` has taken files away, and what is said.
    let warned = async |lose: fn(&Store)| {
        let vault = world("bse-no-lists", both, both, &lists);
        lose(&Store::new(&vault.1));
        let client = BhavcopyClient::with_base("http://127.0.0.1:1").unwrap();
        let id: InstrumentId = "ACME.BO".parse().unwrap();
        let wanted = Wanted::new(Source::Bse, &id).unwrap();
        let (from, to) = (day(FIRST), day(LAST));
        sync(&client, &vault.1, Source::Bse, Some(&wanted), from, to)
            .await
            .unwrap();
        let got = read_adjusted(&vault.1, Source::Bse, &wanted, &id, 0, i64::MAX).unwrap();
        (seen(&got).2.len(), got.warnings.join("\n"))
    };
    assert_eq!(warned(|_| ()).await, (1, String::new()));
    // Without NSE's prices of the day the symbol cannot be checked. The split is applied all the same.
    let (prices, said) = warned(|store| {
        std::fs::remove_file(store.path(DayFile::NseShares, day(SPLIT_DAY))).unwrap();
    })
    .await;
    assert!(prices == 1 && said.contains(SPLIT_DAY), "{said}");
    let (prices, said) = warned(|store| {
        std::fs::remove_dir_all(store.dir(DayFile::NseShares)).unwrap();
    })
    .await;
    assert!(prices == 2 && said.contains("are not loaded"), "{said}");
}

#[tokio::test]
async fn only_the_nse_files_that_are_needed_are_downloaded_for_bse() {
    let both = |d| vec![split_row(d, "ACME")];
    let lists = [("2026-03-02", SPLIT_DAY, "ACME", FIVE)];
    let vault = world("bse-downloads", both, both, &lists);
    let store = Store::new(&vault.1);
    std::fs::remove_dir_all(store.dir(DayFile::NseShares)).unwrap();
    let (client, asked) = super::tests::serve(super::tests::Exchange::default()).await;
    load_nse_lists(&client, &vault.1, day(FIRST), day(LAST))
        .await
        .unwrap();
    let asked = asked.lock().unwrap().requests.join("\n");
    let days = ["20260202", "20260302", "20260316", "20260401"];
    assert_eq!(asked.lines().count(), days.len(), "{asked}");
    assert!(days.iter().all(|d| asked.contains(d)), "{asked}");
}

#[tokio::test]
async fn a_new_symbol_keeps_the_prices_of_the_old_one() {
    let row = |d| {
        let name = if since(d, NEW_NAME) { "NEW" } else { "OLD" };
        vec![(name, "500001", ACME, dec!(100))]
    };
    let vault = world("rename", row, row, &[]);
    for (source, symbol) in [(Source::Nse, "NEW.NS"), (Source::Bse, "NEW.BO")] {
        let got = read(&vault.1, source, symbol, FIRST, LAST).await;
        let all = (day(FIRST), sessions().len(), [dec!(100)].into());
        assert_eq!(seen(&got), all, "{symbol}");
        assert_eq!(
            got.renamed,
            ["NEW was OLD until 2026-03-13; the prices from before are included"]
        );
        assert!(got.warnings.is_empty(), "{:?}", got.warnings);
        assert!(
            got.bars
                .iter()
                .all(|b| b.instrument.to_string().contains("NEW"))
        );
    }
    // The number of a BSE share stays.
    let got = read(&vault.1, Source::Bse, "500001.BO", FIRST, LAST).await;
    assert_eq!(seen(&got).1, sessions().len());
    assert!(got.renamed.is_empty());

    // The old symbol ends, and says why.
    let got = read(&vault.1, Source::Nse, "OLD.NS", FIRST, LAST).await;
    assert_eq!(got.bars.len(), 30);
    assert!(
        got.warnings[0].contains("is called NEW since 2026-03-16; ask for NEW.NS"),
        "{:?}",
        got.warnings
    );

    // Stored as traded, each day under its own symbol, and a test finds both.
    let raw: InstrumentId = "NSE-RAW:NEW.NS".parse().unwrap();
    let stored = vault.1.read_bars(&raw, KIND, 0, i64::MAX).unwrap();
    assert_eq!(date_of(stored[0].open_ts_ns), day(NEW_NAME));
    let id = "NEW.NS".parse().unwrap();
    for from in [None, Some(FIRST)] {
        let (from, to) = date_range(from, Some(LAST)).unwrap();
        let bars = load_bars(Source::Nse, &vault.1, &id, KIND, from, to, 0);
        assert_eq!(bars.await.unwrap().len(), sessions().len(), "{from:?}");
    }
}

#[tokio::test]
async fn a_split_on_the_day_of_the_new_symbol_is_applied_once() {
    let row = |d| {
        let name = if since(d, NEW_NAME) { "NEW" } else { "OLD" };
        vec![split_row(d, name)]
    };
    let from = "2026-03-02";
    for lists in [
        // Announced for the old symbol, for both, and only on the day for the new one.
        vec![(from, SPLIT_DAY, "OLD", FIVE)],
        vec![
            (from, SPLIT_DAY, "OLD", FIVE),
            (from, SPLIT_DAY, "NEW", FIVE),
        ],
        vec![(SPLIT_DAY, SPLIT_DAY, "NEW", FIVE)],
    ] {
        let vault = world("rename-split", row, row, &lists);
        for (source, symbol) in [(Source::Nse, "NEW.NS"), (Source::Bse, "NEW.BO")] {
            let got = read(&vault.1, source, symbol, FIRST, LAST).await;
            let all = (day(FIRST), sessions().len(), [dec!(200)].into());
            assert_eq!(seen(&got), all, "{symbol} {lists:?}");
            assert_eq!(got.actions.len(), 1, "{symbol} {lists:?}");
            assert!(got.warnings.is_empty(), "{symbol}: {:?}", got.warnings);
        }
    }
}

#[tokio::test]
async fn a_split_from_before_the_new_symbol_counts_for_it() {
    let row = |d| {
        let name = if since(d, "2026-04-06") { "NEW" } else { "OLD" };
        vec![split_row(d, name)]
    };
    let lists = [("2026-03-02", SPLIT_DAY, "OLD", FIVE)];
    let vault = world("split-rename", row, row, &lists);
    for (source, symbol) in [(Source::Nse, "NEW.NS"), (Source::Bse, "NEW.BO")] {
        let got = read(&vault.1, source, symbol, FIRST, LAST).await;
        assert_eq!(seen(&got).2, [dec!(200)].into(), "{symbol}");
    }
}

#[tokio::test]
async fn a_share_with_two_new_symbols_keeps_the_prices_of_all_three() {
    // Halted for two days before the second one.
    let row = |d| {
        let halted = ["2026-04-06", "2026-04-07"].map(day).contains(&d);
        let name = match () {
            () if since(d, "2026-04-08") => "C",
            () if since(d, NEW_NAME) => "B",
            () => "A",
        };
        let rows = vec![(name, "", ACME, dec!(100))];
        if halted { Vec::new() } else { rows }
    };
    let vault = world("two-renames", row, |_| Vec::new(), &[]);
    let got = read(&vault.1, Source::Nse, "C.NS", FIRST, LAST).await;
    let all = (day(FIRST), sessions().len() - 2, [dec!(100)].into());
    assert_eq!(seen(&got), all);
    assert_eq!(got.renamed.len(), 2, "{:?}", got.renamed);
    // Only as far back as was asked for.
    let got = read(&vault.1, Source::Nse, "C.NS", "2026-03-20", LAST).await;
    assert_eq!((seen(&got).0, got.renamed.len()), (day("2026-03-20"), 1));
}

#[tokio::test]
async fn a_symbol_that_another_company_has_now_shows_only_that_one() {
    // OLD becomes NEW, and three weeks later, in the middle of a month, OLD is another company.
    let row = |d| {
        let mut rows = vec![if since(d, NEW_NAME) {
            ("NEW", "500001", ACME, dec!(100))
        } else {
            ("OLD", "500001", ACME, dec!(100))
        }];
        if since(d, "2026-04-15") {
            rows.push(("OLD", "500002", OTHER, dec!(110)));
        }
        rows
    };
    // The bonus of the other company is not one of the first.
    let lists = [("2026-04-20", "2026-04-22", "OLD", "BONUS 1:10")];
    let vault = world("reused", row, row, &lists);
    let source = Source::Nse;
    let got = read(&vault.1, source, "NEW.NS", FIRST, LAST).await;
    let all = (day(FIRST), sessions().len(), [dec!(100)].into());
    assert_eq!(seen(&got), all);
    assert!(got.actions.is_empty());

    let got = read(&vault.1, source, "OLD.NS", FIRST, LAST).await;
    assert_eq!(seen(&got).0, day("2026-04-15"));
    assert_eq!(seen(&got).1, 12);
    assert_eq!(got.actions.len(), 1);
    let said = got.warnings.join("\n");
    assert!(
        said.contains("until 2026-04-15 OLD was the symbol of another company"),
        "{said}"
    );
    // A test that ends before that is about the first company.
    let got = read(&vault.1, source, "OLD.NS", FIRST, "2026-03-31").await;
    assert_eq!((seen(&got).0, got.bars.len()), (day(FIRST), 30));
}

#[tokio::test]
async fn a_symbol_that_changes_hands_without_a_day_between_is_cut_there() {
    let row = |d| {
        let isin = if since(d, "2026-03-18") { THIRD } else { OTHER };
        vec![("OLD", "", isin, dec!(100))]
    };
    let vault = world("next-day", row, |_| Vec::new(), &[]);
    let got = read(&vault.1, Source::Nse, "OLD.NS", FIRST, LAST).await;
    assert_eq!(seen(&got).0, day("2026-03-18"));
    assert!(got.renamed.is_empty());
}

#[test]
fn an_isin_says_which_company_it_is_of() {
    assert_eq!(same_company(ACME, ACME_SPLIT), Some(true));
    assert_eq!(same_company(ACME, OTHER), Some(false));
    // Two funds of one house, and a partly paid share.
    let (fund, next) = ("INF204KB14I2", "INF204KB15I9");
    assert_eq!(same_company(fund, fund), Some(true));
    assert_eq!(same_company(fund, next), None);
    assert_eq!(same_company(ACME, "IN9111A01010"), Some(false));
    assert_eq!(same_company(ACME, ""), None);
}
