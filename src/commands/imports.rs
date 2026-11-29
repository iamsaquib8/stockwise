//! Holdings imports beyond the Kite / INDmoney / generic CSV parsers in
//! `holdings.rs`: Groww and Upstox holdings exports, and CAMS / KFintech
//! consolidated account statements (CAS) in casparser's JSON or CSV form.
//!
//! The parsers are pure (text in, rows out) and live in `imports/parse.rs`, so
//! they can be tested with fixtures and fuzzed (`fuzz/`); `import_rows` turns
//! them into `portfolio::ImportRow`s and applies them through the same
//! lot-based path as the other imports: dated transactions (a CAS that covers a
//! scheme's whole history) rebuild its lots, snapshots only sync the quantity.
//! Re-importing changes nothing.

mod parse;

use super::*;
use crate::portfolio::ImportRow;
use parse::{Parsed, ParsedRow, Skipped, mf_symbol};
pub(super) use parse::{find_col, find_col_exact, parse_csv_header, parse_csv_row};

/// The portfolio symbol for a ticker in a stock holdings export.
fn stock_symbol(ticker: &str, market: Market) -> String {
    market::resolve_symbol(&crate::brokers::plain_symbol(ticker), market)
}

pub(super) fn parse_groww(content: &str, market: Market) -> Result<Parsed> {
    parse::parse_groww(content, &|t| stock_symbol(t, market))
}

pub(super) fn parse_upstox(content: &str, market: Market) -> Result<Parsed> {
    parse::parse_upstox(content, &|t| stock_symbol(t, market))
}

/// casparser JSON or CSV, by content.
pub(super) fn parse_cas(content: &str) -> Result<Parsed> {
    parse::parse_cas(content, &demat_symbol)
}

/// The Yahoo ticker for a demat CAS equity: any `.NS` / `.BO` suffix the
/// statement already carries is dropped first, then a BSE listing (`exchange`
/// BSE, or a `.BO` suffix) gets `.BO`, a numeric BSE scrip code (`500325`)
/// gets `.BO`, and everything else is an NSE ticker (`.NS`).
fn demat_symbol(symbol: &str, exchange: Option<&str>) -> String {
    let upper = symbol.trim().to_uppercase();
    let (plain, has_bo) = match upper.strip_suffix(".BO") {
        Some(base) => (base, true),
        None => (upper.as_str(), false),
    };
    let plain = crate::brokers::plain_symbol(plain);
    if plain.is_empty() {
        return String::new();
    }
    if has_bo || exchange.is_some_and(|x| x.trim().eq_ignore_ascii_case("BSE")) {
        format!("{plain}.BO")
    } else {
        market::resolve_symbol(&plain, Market::In)
    }
}

/// Look up the NSE (else BSE) ticker for an ISIN via Yahoo search. Only a
/// single unambiguous equity result is accepted. `Ok(None)` means the search
/// worked and found no listing; a failed search is an error, so a network
/// blip never changes what a row is imported as.
async fn ticker_for_isin(yahoo: &YahooClient, isin: &str) -> Result<Option<String>> {
    let hits = yahoo.search(isin).await?;
    let pick = |suffix: &str| {
        let mut found = hits.iter().filter_map(|h| {
            let s = h.symbol.as_deref()?;
            let equity = h
                .quote_type
                .as_deref()
                .is_none_or(|t| t.eq_ignore_ascii_case("EQUITY") || t.eq_ignore_ascii_case("ETF"));
            (equity && s.ends_with(suffix)).then(|| s.to_uppercase())
        });
        let first = found.next()?;
        found.all(|s| s == first).then_some(first)
    };
    Ok(pick(".NS").or_else(|| pick(".BO")))
}

/// Turn parsed rows into portfolio import rows. A row with a full history
/// becomes its dated buys and sells (the symbol's lots are rebuilt); a
/// snapshot row becomes one undated row (quantity sync). A snapshot without
/// a cost uses the cost of the holding already tracked in the target account,
/// or is skipped.
pub(super) fn to_import_rows(
    portfolio: &Portfolio,
    parsed: &[ParsedRow],
    account: Option<&str>,
) -> (Vec<ImportRow>, Vec<Skipped>) {
    let mut rows = Vec::new();
    let mut skipped = Vec::new();
    for r in parsed {
        let sym = r.symbol.to_uppercase();
        if !r.history.is_empty() {
            rows.extend(r.history.iter().map(|t| ImportRow {
                symbol: sym.clone(),
                qty: t.qty,
                price: t.price,
                date: Some(t.date.clone()),
                sell: t.sell,
                units_as_of: None,
            }));
            continue;
        }
        let existing = {
            let lots = portfolio.lots_in_account(&sym, account);
            let qty: f64 = lots.iter().map(|l| l.qty).sum();
            (qty > 1e-6).then(|| lots.iter().map(|l| l.cost()).sum::<f64>() / qty)
        };
        let Some(price) = r.avg_cost.or(existing) else {
            skipped.push(Skipped {
                what: r.name.clone().unwrap_or_else(|| sym.clone()),
                why: format!(
                    "the statement has no complete purchase cost (units bought before its period, \
                     or a summary/demat statement) — add it once with `portfolio add {sym} <qty> <cost>`; \
                     later imports keep its quantity in sync"
                ),
            });
            continue;
        };
        rows.push(ImportRow {
            symbol: sym,
            qty: r.qty,
            price,
            date: None,
            sell: false,
            units_as_of: None,
        });
    }
    (rows, skipped)
}

/// Resolve ISIN-only rows to tickers, then apply everything through the
/// shared lot-based import (`holdings::apply_import_rows`).
pub(super) async fn import_rows(
    source: &str,
    file: &str,
    replace: bool,
    account: Option<&str>,
    parsed: Parsed,
) -> Result<()> {
    let Parsed {
        mut rows,
        mut skipped,
    } = parsed;

    // Exports that only carry ISINs (Groww) need a ticker lookup.
    if rows.iter().any(|r| r.symbol.is_empty()) {
        let yahoo = YahooClient::new().await;
        for r in rows.iter_mut().filter(|r| r.symbol.is_empty()) {
            let isin = r.isin.clone().unwrap_or_default();
            let what = r.name.clone().unwrap_or(isin.clone());
            let lookup = match &yahoo {
                Ok(y) => ticker_for_isin(y, &isin).await,
                Err(e) => Err(anyhow::anyhow!("{e:#}")),
            };
            match lookup {
                Ok(Some(t)) => r.symbol = t,
                // INF… ISINs with no exchange listing are mutual funds.
                Ok(None) if isin.starts_with("INF") => {
                    r.symbol = mf_symbol(None, Some(&isin)).unwrap_or_default();
                    r.unit = "units";
                }
                Ok(None) => skipped.push(Skipped {
                    what,
                    why: format!(
                        "could not find one NSE/BSE ticker for ISIN {isin} — add it with `portfolio add`"
                    ),
                }),
                Err(e) => skipped.push(Skipped {
                    what,
                    why: format!("ticker lookup failed ({e:#}) — run the import again later"),
                }),
            }
        }
        rows.retain(|r| !r.symbol.is_empty());
    }

    let import_source = format!("import:{source}");
    let resolved_account = account.or_else(|| crate::portfolio::account_of_source(&import_source));
    let portfolio = Portfolio::load()?;
    let (import, not_applied) = to_import_rows(&portfolio, &rows, resolved_account);
    skipped.extend(not_applied);
    for s in &skipped {
        println!("  {} {} — {}", "!".yellow(), s.what, s.why.dimmed());
    }
    if import.iter().any(|r| r.symbol.starts_with("MF:")) {
        println!(
            "  {}",
            "Mutual funds are stored as MF:<AMFI code or ISIN> (units, not shares).".dimmed()
        );
    }
    let redeemed = rows
        .iter()
        .filter(|r| r.qty <= 1e-6 && !r.history.is_empty())
        .count();
    if redeemed > 0 {
        println!(
            "  {}",
            format!("{redeemed} fully redeemed scheme(s) imported as sales (no holding left).")
                .dimmed()
        );
    }
    // CAS rows are already split-free units; nothing to replay.
    super::holdings::apply_import_rows(source, file, import, false, replace, account).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::portfolio as pf;

    fn row(symbol: &str, qty: f64, avg: Option<f64>) -> ParsedRow {
        ParsedRow {
            symbol: symbol.into(),
            isin: None,
            name: None,
            qty,
            avg_cost: avg,
            unit: "shares",
            history: Vec::new(),
        }
    }

    fn apply(portfolio: &mut Portfolio, parsed: &[ParsedRow]) -> Vec<Skipped> {
        let (rows, skipped) = to_import_rows(portfolio, parsed, None);
        portfolio.apply_import(
            &rows,
            pf::ImportOptions {
                source: "import:cas",
                replace: false,
                tradebook: false,
                splits: &[],
                account: None,
            },
        );
        skipped
    }

    fn holding(portfolio: &Portfolio, sym: &str) -> (f64, f64, usize) {
        let h = portfolio.holding(sym).expect("holding");
        (h.shares, h.avg_cost, h.lots.len())
    }

    #[test]
    fn groww_export_skips_preamble_and_na_rows() {
        let p = parse_groww(include_str!("fixtures/groww_holdings.csv"), Market::In).unwrap();
        assert_eq!(p.rows.len(), 2, "{:?}", p.rows);
        assert!(p.skipped.is_empty(), "{:?}", p.skipped);
        let asian = &p.rows[0];
        // Groww has no ticker column: the ISIN is looked up later.
        assert_eq!(asian.symbol, "");
        assert_eq!(asian.isin.as_deref(), Some("INE021A01026"));
        assert_eq!((asian.qty, asian.avg_cost), (100.0, Some(2410.04)));
        assert_eq!(p.rows[1].isin.as_deref(), Some("INF204KB14I2"));
    }

    #[test]
    fn upstox_export_reads_symbols_and_indian_number_format() {
        let p = parse_upstox(include_str!("fixtures/upstox_holdings.csv"), Market::In).unwrap();
        assert_eq!(p.rows.len(), 2, "{:?}", p.rows);
        assert_eq!(p.rows[0].symbol, "YESBANK.NS");
        assert_eq!(p.rows[1].symbol, "BAJAJ-AUTO.NS");
        assert_eq!((p.rows[1].qty, p.rows[1].avg_cost), (1000.0, Some(8912.4)));
    }

    #[test]
    fn unknown_layout_is_a_clear_error() {
        let err = parse_groww("a,b,c\n1,2,3\n", Market::In)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Groww") && err.contains("CSV"), "{err}");
    }

    #[test]
    fn cas_json_uses_stated_cost_then_transactions() {
        let p = parse_cas(include_str!("fixtures/cas_cams.json")).unwrap();
        // Two holdings, and the fund redeemed in full (kept for its sale).
        assert_eq!(p.rows.len(), 3, "{:?}", p.rows);
        let hdfc = &p.rows[0];
        assert_eq!(hdfc.symbol, "MF:118834");
        assert_eq!(hdfc.qty, 23.412);
        assert!((hdfc.avg_cost.unwrap() - 3499.75 / 23.412).abs() < 1e-9);
        // No valuation.cost and numbers instead of strings (older casparser).
        let ppfas = &p.rows[1];
        assert_eq!(ppfas.symbol, "MF:122639");
        assert!((ppfas.avg_cost.unwrap() - 6000.0 / 100.5).abs() < 1e-9);
        // The liquid fund with units from before the statement is skipped, with a reason.
        assert!(p.rows.iter().all(|r| r.symbol != "MF:119091"));
        assert_eq!(p.skipped.len(), 1, "{:?}", p.skipped);
        assert!(p.skipped[0].what.contains("HDFC Liquid"), "{:?}", p.skipped);
        assert!(
            p.skipped[0].why.contains("fully redeemed"),
            "{:?}",
            p.skipped
        );
        // The transactions cover each balance, so they become dated lots.
        assert_eq!(hdfc.history.len(), 2);
        assert!(hdfc.history[1].sell);
        assert_eq!(ppfas.history[0].date, "2023-05-02");

        let mut portfolio = Portfolio::default();
        apply(&mut portfolio, &p.rows);
        let (units, _, lots) = holding(&portfolio, "MF:118834");
        assert!((units - 23.412).abs() < 1e-9);
        assert_eq!(lots, 1);
        assert_eq!(
            portfolio.holding("MF:118834").unwrap().lots[0].date,
            "2024-04-02"
        );
        // The redemption is a realized sale, for `tax`.
        assert_eq!(portfolio.realized.len(), 2);
        apply(&mut portfolio, &p.rows);
        assert_eq!(portfolio.realized.len(), 2);
        assert!((holding(&portfolio, "MF:118834").0 - 23.412).abs() < 1e-9);
    }

    #[test]
    fn fully_redeemed_scheme_records_its_sale_and_no_holding() {
        let p = parse_cas(include_str!("fixtures/cas_cams.json")).unwrap();
        let axis = p.rows.iter().find(|r| r.symbol == "MF:120465").unwrap();
        assert_eq!((axis.qty, axis.history.len()), (0.0, 2));

        let mut portfolio = Portfolio::default();
        apply(&mut portfolio, &p.rows);
        assert!(portfolio.holding("MF:120465").is_none());
        let sales: Vec<_> = portfolio
            .realized
            .iter()
            .filter(|s| s.symbol == "MF:120465")
            .collect();
        assert_eq!(sales.len(), 1);
        assert_eq!(sales[0].sell_date, "2025-06-10");
        // 100 units: bought for 5,000, sold for 7,000.
        assert!((sales[0].qty - 100.0).abs() < 1e-9);
        assert!((sales[0].sell_price * sales[0].qty - 7000.0).abs() < 1e-6);
        assert!((sales[0].buy_price * sales[0].qty - 5000.0).abs() < 1e-6);
        // Importing again changes nothing.
        apply(&mut portfolio, &p.rows);
        assert_eq!(
            portfolio
                .realized
                .iter()
                .filter(|s| s.symbol == "MF:120465")
                .count(),
            1
        );
        assert!(portfolio.holding("MF:120465").is_none());
    }

    #[test]
    fn fully_redeemed_csv_scheme_records_its_sale() {
        let csv = "amc,folio,pan,scheme,advisor,isin,amfi,date,description,amount,units,nav,balance,type,dividend\n\
X AMC,1,P,X Fund,,INF000000001,1,2024-04-02,Purchase,5000,100,50,100,PURCHASE,\n\
X AMC,1,P,X Fund,,INF000000001,1,2025-06-10,Redemption,7000,-100,70,0,REDEMPTION,\n\
X AMC,1,P,Old Fund,,INF000000002,2,2024-06-01,Redemption,4900,-1,4900,0,REDEMPTION,\n";
        let p = parse_cas(csv).unwrap();
        // Old Fund sold units the file never bought: skipped with a reason.
        assert_eq!(p.rows.len(), 1, "{:?}", p.rows);
        assert_eq!((p.rows[0].symbol.as_str(), p.rows[0].qty), ("MF:1", 0.0));
        assert_eq!(p.skipped.len(), 1, "{:?}", p.skipped);
        assert!(p.skipped[0].why.contains("fully redeemed"));

        let mut portfolio = Portfolio::default();
        apply(&mut portfolio, &p.rows);
        assert_eq!(portfolio.realized.len(), 1);
        assert!(portfolio.holdings.is_empty());
    }

    #[test]
    fn cas_csv_rebuilds_holdings_per_folio() {
        let p = parse_cas(include_str!("fixtures/cas_cams.csv")).unwrap();
        assert_eq!(p.rows.len(), 2);
        assert_eq!(p.rows[0].qty, 23.412);
        let expected = 5000.0 * (23.412 / 33.412);
        assert!((p.rows[0].avg_cost.unwrap() * 23.412 - expected).abs() < 1e-6);
        assert_eq!(
            (p.rows[1].qty, p.rows[1].avg_cost),
            (6.5, Some(1000.0 / 6.5))
        );

        // Two folios of one scheme add up; re-importing never doubles them.
        let mut portfolio = Portfolio::default();
        apply(&mut portfolio, &p.rows);
        apply(&mut portfolio, &p.rows);
        assert_eq!(portfolio.holdings.len(), 1);
        let (units, _, lots) = holding(&portfolio, "MF:118834");
        assert!((units - 29.912).abs() < 1e-9);
        assert_eq!(lots, 2);
    }

    #[test]
    fn units_bought_before_the_statement_period_have_no_cost() {
        // 100 units carried in, 10 bought in the period: averaging only the
        // 10 would misstate the cost of all 110.
        let json = r#"{"folios":[{"folio":"1","schemes":[{"scheme":"X Fund","amfi":"1","isin":"INF000000001",
            "open":"100","close":"110","close_calculated":"110","valuation":{"date":"2025-03-31","nav":"100","value":"11000"},
            "transactions":[{"date":"2024-05-01","description":"Purchase","amount":"1000","units":"10","nav":"100","balance":"110","type":"PURCHASE"}]}]}]}"#;
        let p = parse_cas(json).unwrap();
        assert_eq!((p.rows[0].qty, p.rows[0].avg_cost), (110.0, None));
        assert!(p.rows[0].history.is_empty());

        let csv = "amc,folio,pan,scheme,advisor,isin,amfi,date,description,amount,units,nav,balance,type,dividend\n\
X AMC,1,P,X Fund,,INF000000001,1,2024-05-01,Purchase,1000,10,100,110,PURCHASE,\n";
        let p = parse_cas(csv).unwrap();
        assert_eq!((p.rows[0].qty, p.rows[0].avg_cost), (110.0, None));
    }

    #[test]
    fn cas_summary_csv_has_no_cost() {
        let p = parse_cas(include_str!("fixtures/cas_summary.csv")).unwrap();
        assert_eq!(p.rows.len(), 1);
        assert_eq!((p.rows[0].qty, p.rows[0].avg_cost), (23.412, None));
    }

    #[test]
    fn demat_cas_equities_update_quantities_only() {
        let p = parse_cas(include_str!("fixtures/cas_nsdl.json")).unwrap();
        assert_eq!(p.rows.len(), 3);
        assert_eq!(p.rows[0].symbol, "HDFCBANK.NS");
        assert_eq!(p.rows[0].avg_cost, None);
        assert_eq!(p.rows[2].symbol, "MF:122639");
        assert_eq!(p.rows[2].avg_cost, Some(60.0));

        let mut portfolio = Portfolio::default();
        portfolio.add("HDFCBANK.NS", 90.0, 1500.0);
        let skipped = apply(&mut portfolio, &p.rows);
        // HDFCBANK: quantity synced, cost kept. RELIANCE: no cost, not held → skipped.
        assert_eq!(skipped.len(), 1);
        assert!(
            skipped[0].why.contains("portfolio add RELIANCE.NS"),
            "{:?}",
            skipped
        );
        let (shares, avg, _) = holding(&portfolio, "HDFCBANK.NS");
        assert!((shares - 100.0).abs() < 1e-9);
        assert!((avg - 1500.0).abs() < 1e-9);
        assert!(portfolio.holding("RELIANCE.NS").is_none());
        assert!(portfolio.holding("MF:122639").is_some());
    }

    #[test]
    fn demat_cas_tickers_get_one_correct_suffix() {
        let sym = |s: &str, x: Option<&str>| demat_symbol(s, x);
        // Plain tickers are NSE; an explicit BSE exchange is BSE.
        assert_eq!(sym("tcs", Some("NSE")), "TCS.NS");
        assert_eq!(sym("TCS", None), "TCS.NS");
        assert_eq!(sym("ABCBSE", Some("bse")), "ABCBSE.BO");
        // Numeric scrip codes are BSE, whatever the exchange field says.
        assert_eq!(sym("500325", None), "500325.BO");
        assert_eq!(sym("500325", Some("NSE")), "500325.BO");
        assert_eq!(sym("500325", Some("BSE")), "500325.BO");
        // An existing suffix is not doubled.
        assert_eq!(sym("TCS.NS", None), "TCS.NS");
        assert_eq!(sym("TCS.NS", Some("NSE")), "TCS.NS");
        assert_eq!(sym("500325.BO", None), "500325.BO");
        assert_eq!(sym("500325.NS", None), "500325.BO");
        assert_eq!(sym("RELIANCE.BO", Some("NSE")), "RELIANCE.BO");
        assert_eq!(sym("M&M", None), "M&M.NS");
        assert_eq!(sym("  ", None), "");
    }

    #[test]
    fn demat_cas_json_with_bse_codes_and_suffixed_tickers() {
        let json = r#"{"accounts":[{"equities":[
            {"isin":"INE002A01018","name":"RELIANCE","num_shares":"8","symbol":"500325"},
            {"isin":"INE467B01029","name":"TCS","num_shares":"3","symbol":"TCS.NS","exchange":"NSE"},
            {"isin":"INE000000001","name":"BSE ONLY","num_shares":"5","symbol":"532540.BO"},
            {"isin":"INE000000002","name":"EXPLICIT BSE","num_shares":"2","symbol":"ABCD","exchange":"BSE"}
        ],"mutual_funds":[]}]}"#;
        let p = parse_cas(json).unwrap();
        let symbols: Vec<&str> = p.rows.iter().map(|r| r.symbol.as_str()).collect();
        assert_eq!(symbols, ["500325.BO", "TCS.NS", "532540.BO", "ABCD.BO"]);
    }

    #[test]
    fn reimport_is_idempotent() {
        let rows = vec![
            row("TCS.NS", 10.0, Some(3500.0)),
            row("INFY.NS", 5.0, Some(1500.0)),
        ];
        let mut portfolio = Portfolio::default();
        apply(&mut portfolio, &rows);
        let snapshot = |p: &Portfolio| -> Vec<_> {
            p.holdings
                .iter()
                .map(|h| (h.symbol.clone(), h.shares, h.avg_cost, h.lots.len()))
                .collect()
        };
        let first = snapshot(&portfolio);
        apply(&mut portfolio, &rows);
        assert_eq!(first, snapshot(&portfolio));
    }

    #[test]
    fn pdf_input_explains_casparser() {
        let err = parse_cas("%PDF-1.7 ...").unwrap_err().to_string();
        assert!(err.contains("casparser"), "{err}");
    }

    #[test]
    fn excel_serial_dates_parse_in_tradebooks() {
        // 45366 in Excel's 1900 epoch (1899-12-30 + 45366) = 2024-03-15.
        let d = pf::parse_trade_date("45366", false).unwrap();
        assert_eq!(d.to_string(), "2024-03-15");
    }

    fn mock_yahoo(server_url: &str) -> YahooClient {
        let base = server_url.to_string();
        YahooClient::for_tests_with_rewrite(reqwest::Client::new(), "c", move |url: &str| {
            let parsed = reqwest::Url::parse(url).unwrap();
            format!("{}{}?{}", base, parsed.path(), parsed.query().unwrap_or(""))
        })
    }

    fn dated_buy(symbol: &str) -> ImportRow {
        ImportRow {
            symbol: symbol.into(),
            qty: 73.0,
            price: 4109.58,
            date: Some("2022-06-01".into()),
            sell: false,
            units_as_of: None,
        }
    }

    #[tokio::test]
    async fn split_check_skips_a_symbol_yahoo_has_no_chart_for() {
        // Mindtree trades become LTIM.NS, which Yahoo answers with a 404.
        let server = crate::testutil::MockServer::start(vec![(404, "Not Found".into())]).await;
        let client = mock_yahoo(&server.url);
        let rows = vec![dated_buy("LTIM.NS")];
        let sym = "LTIM.NS".to_string();
        let (found, unchecked) =
            super::super::holdings::fetch_import_splits(&client, &rows, &[&sym])
                .await
                .unwrap();
        assert!(found.is_empty());
        assert_eq!(unchecked, vec!["LTIM.NS".to_string()]);
    }

    #[tokio::test]
    async fn split_check_still_fails_on_other_errors() {
        let server = crate::testutil::MockServer::start(vec![(403, "Forbidden".into())]).await;
        let client = mock_yahoo(&server.url);
        let rows = vec![dated_buy("LTIM.NS")];
        let sym = "LTIM.NS".to_string();
        let err = super::super::holdings::fetch_import_splits(&client, &rows, &[&sym])
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("nothing was changed"),
            "{err:#}"
        );
    }

    #[test]
    fn two_sheet_workbook_imports_only_the_holdings_sheet() {
        // Tab 1 is a mutual-fund sheet (Fund, Units, NAV, ISIN), tab 2 the stocks.
        let sheets =
            crate::xlsx::read_workbook(include_bytes!("../fixtures/holdings_two_sheets.xlsx"))
                .unwrap();
        for source in ["kite", "groww", "upstox", "indmoney", "csv"] {
            let chosen = crate::xlsx::pick_sheet(&sheets, None, |csv| {
                super::holdings::sheet_has_header(source, csv)
            })
            .unwrap();
            assert_eq!(chosen.name, "Equity", "{source}");
        }
        let csv = crate::xlsx::pick_sheet(&sheets, None, |c| {
            super::holdings::sheet_has_header("groww", c)
        })
        .unwrap()
        .to_csv();
        let parsed = parse_groww(&csv, Market::In).unwrap();
        // INFY only: the fund on the other sheet is not read with these columns.
        assert_eq!(parsed.rows.len(), 1, "{:?}", parsed.rows);
        assert_eq!(parsed.rows[0].symbol, "INFY.NS");
        assert_eq!(
            (parsed.rows[0].qty, parsed.rows[0].avg_cost),
            (10.0, Some(1500.0))
        );
        // `--sheet` picks the other one by name; the importer then reports its own error.
        let funds = crate::xlsx::pick_sheet(&sheets, Some("mutual funds"), |_| false).unwrap();
        assert!(parse_groww(&funds.to_csv(), Market::In).is_err());
    }
}
