use super::*;
use crate::cli::portfolio::declared_positions;
use rust_decimal_macros::dec;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub(super) struct Folder(pub PathBuf);

impl Folder {
    pub fn new(tag: &str) -> Self {
        let name = format!("stockwise-holdings-{tag}-{}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }

    pub fn file(&self, text: &str) -> PathBuf {
        let path = self.0.join("made-up.csv");
        std::fs::write(&path, text).unwrap();
        path
    }

    fn save(&self, new: &Snapshot) {
        write_json(&snapshot_path(&self.saved(), new.broker), new).unwrap();
    }

    pub fn saved(&self) -> PathBuf {
        self.0.join("holdings")
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Stands in for Yahoo's search and keeps the first line of each request.
async fn yahoo() -> (YahooFeed, Arc<Mutex<Vec<String>>>) {
    yahoo_while(|| {}).await
}

/// The same, and `meanwhile` happens before each answer.
async fn yahoo_while(
    meanwhile: impl Fn() + Send + 'static,
) -> (YahooFeed, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&asked);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = vec![0; 4096];
            let n = stream.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..n]).into_owned();
            let line = request.lines().next().unwrap_or_default().to_string();
            let (status, quotes) = if line.contains("INE021A01026") {
                (
                    200,
                    r#"{"symbol":"ASIANPAINT.NS","quoteType":"EQUITY","shortname":"ASIAN PAINTS LIMITED"}"#,
                )
            } else if line.contains("INF204KB14I2") {
                (
                    200,
                    r#"{"symbol":"NIFTYBEES.NS","quoteType":"EQUITY","longname":"Nippon India ETF Nifty 50 BeES"}"#,
                )
            } else if line.contains("INE000A00039") {
                (
                    200,
                    r#"{"symbol":"TWO.BO","quoteType":"EQUITY","shortname":"LISTED TWICE LTD"}"#,
                )
            } else if line.contains("q=TWO.NS") {
                (
                    200,
                    r#"{"symbol":"TWO.NS","quoteType":"EQUITY","shortname":"LISTED TWICE LTD"}"#,
                )
            } else if line.contains("INE000A00021") {
                (404, "")
            } else {
                (200, "")
            };
            log.lock().unwrap().push(line);
            meanwhile();
            let body = format!(r#"{{"quotes":[{quotes}]}}"#);
            let answer = format!(
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(answer.as_bytes()).await;
        }
    });
    (YahooFeed::with_base_url(url).unwrap(), asked)
}

/// As it is without any answer about splits.
fn read_imported(folder: &Path, cfg: &WorkspaceConfig) -> Result<splits::Shown> {
    splits::shown(folder, cfg, splits::saved(folder)?, &Default::default(), 0)
}

fn add_imported(folder: &Path, cfg: &WorkspaceConfig) -> Result<WorkspaceConfig> {
    Ok(read_imported(folder, cfg)?.cfg)
}

const ROWS: &str = "ASIAN PAINTS LIMITED,INE021A01026,100,2410.04\n\
                    NIPPON INDIA ETF NIFTY BEES,INF204KB14I2,10,250.5\n\
                    MADE UP LIMITED,INE000A00005,5,10\n";

fn file(day: &str, rows: &str) -> String {
    format!(
        "Name,A PERSON\nUnique Client Code,0000000000\n\
         Holdings statement for stocks as on {day}\nStock Name,ISIN,Quantity,Average buy price\n{rows}"
    )
}

async fn import(feed: &YahooFeed, folder: &Folder, text: &str) -> Result<Found> {
    let cfg = WorkspaceConfig::default();
    let path = folder.file(text);
    look(
        feed,
        &folder.saved(),
        &cfg,
        Broker::Groww,
        &path,
        &[],
        &PasswordArgs::default(),
    )
    .await
}

#[tokio::test]
async fn a_first_import_matches_shares_and_saves_nothing_by_itself() {
    let (feed, asked) = yahoo().await;
    let folder = Folder::new("first");
    let found = import(&feed, &folder, &file("20-10-2026", ROWS))
        .await
        .unwrap();
    assert!(found.changed());
    let symbols: Vec<&str> = found
        .new
        .holdings
        .iter()
        .map(|h| h.symbol.as_str())
        .collect();
    assert_eq!(symbols, ["ASIANPAINT.NS", "NIFTYBEES.NS"]);
    assert_eq!(found.new.left_out[0].isin, "INE000A00005");
    assert!(!snapshot_path(&folder.saved(), Broker::Groww).exists());

    let text = preview(&found);
    for part in [
        "as of 2026-10-20",
        "ASIANPAINT.NS",
        "243509.00 INR",
        "MADE UP LIMITED",
        "--match INE000A00005=",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert!(!text.contains("PERSON") && !text.contains("0000000000"));

    // Only ISINs are sent, one request each.
    let asked = asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 3);
    for (line, isin) in asked
        .iter()
        .zip(["INE021A01026", "INF204KB14I2", "INE000A00005"])
    {
        assert_eq!(
            *line,
            format!("GET /v1/finance/search?q={isin}&quotesCount=8&newsCount=0 HTTP/1.1")
        );
    }
}

#[tokio::test]
async fn the_same_file_again_changes_nothing_and_asks_for_no_known_isin() {
    let (feed, asked) = yahoo().await;
    let folder = Folder::new("again");
    let text = file("20-10-2026", ROWS);
    folder.save(&import(&feed, &folder, &text).await.unwrap().new);
    asked.lock().unwrap().clear();
    let again = import(&feed, &folder, &text).await.unwrap();
    assert!(!again.changed());
    let asked = asked.lock().unwrap().join("\n");
    assert!(
        !asked.contains("INE021A01026") && !asked.contains("INF204KB14I2"),
        "{asked}"
    );
}

#[tokio::test]
async fn a_newer_file_replaces_the_old_shares_and_an_older_one_is_refused() {
    let (feed, _) = yahoo().await;
    let folder = Folder::new("newer");
    folder.save(
        &import(&feed, &folder, &file("20-10-2026", ROWS))
            .await
            .unwrap()
            .new,
    );
    let newer = file("21-10-2026", "ASIAN PAINTS LIMITED,INE021A01026,40,2400\n");
    let found = import(&feed, &folder, &newer).await.unwrap();
    assert!(preview(&found).contains("replaces 3 saved shares as of 2026-10-20"));
    folder.save(&found.new);
    let cfg = add_imported(&folder.saved(), &WorkspaceConfig::default()).unwrap();
    assert_eq!(cfg.lots.len(), 1);
    assert_eq!(cfg.lots[0].qty.as_decimal(), dec!(40));

    let err = import(&feed, &folder, &file("19-10-2026", ROWS))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("from 2026-10-21"), "{err}");
    // All sold.
    let none = import(&feed, &folder, &file("22-10-2026", ""))
        .await
        .unwrap();
    assert!(none.changed() && none.new.holdings.is_empty());
}

#[tokio::test]
async fn imported_shares_join_the_typed_ones_and_each_counts_once() {
    let (feed, _) = yahoo().await;
    let folder = Folder::new("typed");
    let cfg = WorkspaceConfig::load_from_str(
        "[[lots]]\nsymbol = \"NSE:ASIANPAINT\"\nqty = \"7\"\nunit_cost = \"2000\"\n\
         [[lots]]\nsymbol = \"AAPL\"\nqty = \"1\"\nunit_cost = \"180\"\n",
    )
    .unwrap();
    let path = folder.file(&file("20-10-2026", ROWS));
    let found = look(
        &feed,
        &folder.saved(),
        &cfg,
        Broker::Groww,
        &path,
        &[],
        &PasswordArgs::default(),
    )
    .await
    .unwrap();
    assert_eq!(found.typed, ["ASIANPAINT.NS"]);
    assert!(preview(&found).contains("Both are counted"));
    folder.save(&found.new);

    let shown = declared_positions(&add_imported(&folder.saved(), &cfg).unwrap());
    let held: Vec<(String, Decimal)> = shown
        .iter()
        .map(|p| (p.instrument.symbol().to_string(), p.net_qty()))
        .collect();
    let want = [
        ("ASIANPAINT", dec!(107)),
        ("AAPL", dec!(1)),
        ("NIFTYBEES.NS", dec!(10)),
    ];
    assert_eq!(held, want.map(|(symbol, qty)| (symbol.to_string(), qty)));

    let notes = read_imported(&folder.saved(), &cfg).unwrap().dates;
    assert_eq!(
        notes,
        ["your Groww holdings are as of 2026-10-20; left out: MADE UP LIMITED"]
    );
}

#[tokio::test]
async fn a_typed_match_settles_a_share_and_is_remembered() {
    let (feed, asked) = yahoo().await;
    let folder = Folder::new("match");
    let path = folder.file(&file("20-10-2026", ROWS));
    let cfg = WorkspaceConfig::default();
    let mine = |isin: &str| [(isin.to_string(), "MADEUP.BO".to_string())];
    let matches = mine("INE000A00005");
    let found = look(
        &feed,
        &folder.saved(),
        &cfg,
        Broker::Groww,
        &path,
        &matches,
        &PasswordArgs::default(),
    )
    .await
    .unwrap();
    assert!(found.new.left_out.is_empty());
    assert_eq!(found.new.holdings[2].symbol, "MADEUP.BO");
    asked.lock().unwrap().clear();
    let again = look(
        &feed,
        &folder.saved(),
        &cfg,
        Broker::Groww,
        &path,
        &[],
        &PasswordArgs::default(),
    )
    .await
    .unwrap();
    assert_eq!(again.new, found.new);
    assert!(asked.lock().unwrap().is_empty());

    let other = mine("INE000A00013");
    let err = look(
        &feed,
        &folder.saved(),
        &cfg,
        Broker::Groww,
        &path,
        &other,
        &PasswordArgs::default(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("not in the file"), "{err}");
}

#[tokio::test]
async fn when_yahoo_does_not_answer_nothing_is_imported_in_part() {
    let (feed, asked) = yahoo().await;
    let folder = Folder::new("offline");
    let text = file(
        "20-10-2026",
        "ASIAN PAINTS LIMITED,INE021A01026,100,2410\nX,INE000A00021,1,1\n",
    );
    let err = import(&feed, &folder, &text).await.unwrap_err();
    assert!(err.to_string().contains("nothing was imported"), "{err:#}");
    // The answer that did come is kept.
    asked.lock().unwrap().clear();
    import(&feed, &folder, &text).await.unwrap_err();
    assert!(!asked.lock().unwrap().join("").contains("INE021A01026"));
}

#[tokio::test]
async fn a_share_without_a_cost_is_left_out_and_not_asked_for() {
    let (feed, asked) = yahoo().await;
    let folder = Folder::new("no-cost");
    let found = import(
        &feed,
        &folder,
        &file("20-10-2026", "MOVED IN,INE021A01026,5,0\n"),
    )
    .await
    .unwrap();
    assert!(found.new.holdings.is_empty());
    assert!(
        found.new.left_out[0]
            .reason
            .contains("no average buy price")
    );
    assert!(asked.lock().unwrap().is_empty());
}

#[test]
fn damaged_and_newer_files_say_which_one_and_what_to_do() {
    let folder = Folder::new("damaged");
    let cfg = WorkspaceConfig::default();
    assert_eq!(add_imported(&folder.saved(), &cfg).unwrap(), cfg);
    let path = snapshot_path(&folder.saved(), Broker::Groww);
    std::fs::create_dir_all(folder.saved()).unwrap();
    let whole = |format: u32, cost: &str| {
        format!(
            r#"{{"format":{format},"broker":"groww","as_of":null,"left_out":[],"holdings":[
            {{"isin":"INE021A01026","symbol":"ASIANPAINT.NS","name":"A","quantity":"1","average_price":"{cost}"}}]}}"#
        )
    };
    for (body, why) in [
        ("{".to_string(), "import your file again"),
        (whole(2, "1"), "newer StockWise"),
        (whole(1, "-1"), "damaged"),
    ] {
        std::fs::write(&path, body).unwrap();
        let err = format!("{:#}", add_imported(&folder.saved(), &cfg).unwrap_err());
        assert!(err.contains(why) && err.contains("groww.json"), "{err}");
    }
    std::fs::write(&path, whole(1, "1")).unwrap();
    assert_eq!(add_imported(&folder.saved(), &cfg).unwrap().lots.len(), 1);
}

#[cfg(unix)]
#[test]
fn what_is_saved_is_readable_only_by_the_user() {
    use std::os::unix::fs::PermissionsExt;
    let folder = Folder::new("private");
    folder.save(&Snapshot {
        format: FORMAT,
        broker: Broker::Groww,
        as_of: None,
        holdings: Vec::new(),
        left_out: Vec::new(),
    });
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&folder.saved()), 0o700);
    assert_eq!(mode(&snapshot_path(&folder.saved(), Broker::Groww)), 0o600);
    assert_eq!(std::fs::read_dir(folder.saved()).unwrap().count(), 1);
}

#[test]
fn csv_output_never_starts_a_formula() {
    let new = Snapshot {
        format: FORMAT,
        broker: Broker::Groww,
        as_of: None,
        holdings: Vec::new(),
        left_out: vec![LeftOut {
            isin: "INE000A00005".into(),
            name: "=HYPERLINK(1)".into(),
            quantity: dec!(5),
            reason: "a, b".into(),
        }],
    };
    assert!(preview_csv(&new).ends_with("\nINE000A00005,,'=HYPERLINK(1),5,,\"a, b\""));
}

#[tokio::test]
async fn nse_is_taken_also_when_yahoo_names_only_the_bse_listing() {
    let (feed, _) = yahoo().await;
    let folder = Folder::new("both");
    let text = file("20-10-2026", "LISTED TWICE LIMITED,INE000A00039,5,10\n");
    let found = import(&feed, &folder, &text).await.unwrap();
    assert_eq!(found.new.holdings[0].symbol, "TWO.NS");
}

#[tokio::test]
async fn a_file_without_a_date_never_replaces_dated_holdings() {
    let (feed, _) = yahoo().await;
    let folder = Folder::new("undated");
    let undated = "Stock Name,ISIN,Quantity,Average buy price\n\
                   ASIAN PAINTS LIMITED,INE021A01026,40,2400\n";
    let first = import(&feed, &folder, undated).await.unwrap();
    assert_eq!(first.new.as_of, None);
    folder.save(&first.new);
    // Without a date there is nothing to compare with.
    assert!(!import(&feed, &folder, undated).await.unwrap().changed());

    let dated = import(&feed, &folder, &file("20-10-2026", ROWS))
        .await
        .unwrap();
    folder.save(&dated.new);
    for text in [undated.to_string(), file("2026-10-01", ROWS)] {
        let err = import(&feed, &folder, &text).await.unwrap_err().to_string();
        for part in ["no date", "2026-10-20", "delete", "groww.json"] {
            assert!(err.contains(part), "{part}: {err}");
        }
    }
}

#[tokio::test]
async fn holdings_saved_while_an_import_waited_are_not_overwritten() {
    let (feed, _) = yahoo().await;
    let folder = Folder::new("meanwhile");
    let day = |day: &str| file(day, ROWS);
    let waiting = import(&feed, &folder, &day("21-10-2026")).await.unwrap();
    let other = import(&feed, &folder, &day("22-10-2026")).await.unwrap();
    save(&folder.saved(), &other).unwrap();
    let err = save(&folder.saved(), &waiting).unwrap_err().to_string();
    assert!(err.contains("nothing was saved"), "{err}");
    let kept = load(&folder.saved(), Broker::Groww).unwrap();
    assert_eq!(kept.as_ref(), Some(&other.new));
}

/// The first import of a broker waits for the answer, and in another terminal one of its shares is renamed.
#[tokio::test]
async fn an_import_does_not_bring_back_a_symbol_that_was_renamed_meanwhile() {
    let (feed, _) = yahoo().await;
    let folder = Folder::new("renamed-meanwhile");
    let waiting = import(&feed, &folder, &file("21-10-2026", ROWS))
        .await
        .unwrap();
    let held = &waiting.new.holdings[0];
    let chosen = [(held.isin.clone(), "NEWNAME.NS".to_string())];
    isin::add(&folder.saved().join(SYMBOLS), &chosen, Vec::new()).unwrap();
    let err = save(&folder.saved(), &waiting).unwrap_err().to_string();
    assert!(err.contains("was renamed to NEWNAME.NS"), "{err}");
    assert!(load(&folder.saved(), Broker::Groww).unwrap().is_none());
    let again = import(&feed, &folder, &file("21-10-2026", ROWS))
        .await
        .unwrap();
    save(&folder.saved(), &again).unwrap();
}

#[tokio::test]
async fn a_symbol_another_import_saved_meanwhile_is_kept() {
    let folder = Folder::new("symbols");
    let path = folder.saved().join("symbols.json");
    let theirs = [("INE021A01026", "MINE.BO"), ("INE000A00013", "OTHER.NS")];
    let theirs = theirs.map(|(isin, symbol)| (isin.to_string(), symbol.to_string()));
    let theirs = std::collections::BTreeMap::from(theirs);
    let meanwhile = (path.clone(), theirs.clone());
    let (feed, _) = yahoo_while(move || write_json(&meanwhile.0, &meanwhile.1).unwrap()).await;
    import(&feed, &folder, &file("20-10-2026", ROWS))
        .await
        .unwrap();
    let known: std::collections::BTreeMap<String, String> = read_json(&path).unwrap().unwrap();
    let mut want = theirs;
    want.insert("INF204KB14I2".into(), "NIFTYBEES.NS".into());
    assert_eq!(known, want);
}

#[tokio::test]
async fn zerodhas_shares_are_matched_by_their_symbol_and_join_those_of_groww() {
    let (feed, _) = yahoo().await;
    let folder = Folder::new("zerodha");
    folder.save(
        &import(&feed, &folder, &file("20-10-2026", ROWS))
            .await
            .unwrap()
            .new,
    );
    let text = "Client ID,ZZ0000\nEquity Holdings Statement as on 2026-10-21\n\
        Symbol,ISIN,Sector,Quantity Available,Quantity Discrepant,Quantity Long Term,\
        Quantity Pledged (Margin),Quantity Pledged (Loan),Average Price\n\
        ASIANPAINT,INE021A01026,PAINTS,7,0,0,3,0,2400\n\
        TWO,INE000A00039,OTHER,5,1,0,0,0,10\n\
        NIFTY,INF204KB14I2,ETF,5,0,0,0,0,250\n";
    // Yahoo is asked anew: a symbol that only looks like the one it has is not taken.
    std::fs::remove_file(folder.saved().join(SYMBOLS)).unwrap();
    let path = folder.file(text);
    let cfg = WorkspaceConfig::default();
    let found = look(
        &feed,
        &folder.saved(),
        &cfg,
        Broker::Zerodha,
        &path,
        &[],
        &PasswordArgs::default(),
    )
    .await
    .unwrap();
    let [held] = found.new.holdings.as_slice() else {
        panic!("{:?}", found.new)
    };
    assert_eq!(
        (held.symbol.as_str(), held.quantity),
        ("ASIANPAINT.NS", dec!(10))
    );
    let reasons: Vec<&str> = found
        .new
        .left_out
        .iter()
        .map(|l| l.reason.as_str())
        .collect();
    assert!(reasons[0].contains("discrepant"), "{reasons:?}");
    assert!(reasons[1].contains("NIFTYBEES.NS"), "{reasons:?}");
    let shown = preview(&found);
    for part in [
        "Zerodha holdings as of 2026-10-21",
        "3 are pledged",
        "--match INF204KB14I2=",
    ] {
        assert!(shown.contains(part), "{part}: {shown}");
    }
    assert!(!shown.contains("ZZ0000"), "{shown}");

    folder.save(&found.new);
    let lots = add_imported(&folder.saved(), &cfg).unwrap().lots;
    let shares: Vec<Decimal> = lots.iter().map(|lot| lot.qty.as_decimal()).collect();
    assert_eq!(shares, [dec!(100), dec!(10), dec!(10)]);
}

/// Else every later file would be older than this one, and refused.
#[tokio::test]
async fn a_file_from_the_future_is_refused() {
    let (feed, _) = yahoo().await;
    let folder = Folder::new("future");
    let err = import(&feed, &folder, &file("20-10-2126", ROWS)).await;
    let err = err.unwrap_err().to_string();
    assert!(err.contains("2126-10-20, which is in the future"), "{err}");
}

#[tokio::test]
async fn csv_holdings_remembers_isin_symbol_on_save_not_preview() {
    let (feed, asked) = yahoo().await;
    let folder = Folder::new("csv-isin-pair");
    let cfg = WorkspaceConfig::default();
    let holdings_file =
        folder.file("isin,symbol,quantity,average_price\nINE000A00099,TCS.NS,10,3500\n");
    let found = look(
        &feed,
        &folder.saved(),
        &cfg,
        Broker::Csv,
        &holdings_file,
        &[],
        &PasswordArgs::default(),
    )
    .await
    .unwrap();
    assert!(asked.lock().unwrap().is_empty());
    // Preview must not remember the pair before the user saves.
    assert!(!folder.saved().join(SYMBOLS).exists());

    save(&folder.saved(), &found).unwrap();
    let known: BTreeMap<String, String> = read_json(&folder.saved().join(SYMBOLS))
        .unwrap()
        .unwrap_or_default();
    assert_eq!(
        known.get("INE000A00099").map(String::as_str),
        Some("TCS.NS")
    );

    // A later CSV trades file with only the ISIN resolves from symbols.json.
    let trades_csv = "date,side,quantity,price,isin\n2026-03-16,buy,10,3500,INE000A00099\n";
    let read = own::trades(&table::parse(trades_csv.as_bytes()).unwrap(), &known).unwrap();
    assert_eq!(read.trades.len(), 1);
    assert_eq!(read.trades[0].symbol, "TCS.NS");
    assert_eq!(read.trades[0].exchange, "NSE");
}

/// A CSV file keeps the symbol that the share had when it was written. The one that is known for the ISIN counts.
#[tokio::test]
async fn a_csv_share_with_a_known_isin_gets_the_symbol_that_is_known_for_it() {
    let (feed, asked) = yahoo().await;
    let folder = Folder::new("csv-known-isin");
    std::fs::create_dir_all(folder.saved()).unwrap();
    let known = folder.saved().join(SYMBOLS);
    std::fs::write(&known, r#"{"INE000A00099":"NEWNAME.NS"}"#).unwrap();
    let cfg = WorkspaceConfig::default();
    let file = folder.file("isin,symbol,quantity,average_price\nINE000A00099,OLDNAME.NS,10,3500\n");
    let found = look(
        &feed,
        &folder.saved(),
        &cfg,
        Broker::Csv,
        &file,
        &[],
        &PasswordArgs::default(),
    )
    .await
    .unwrap();
    assert_eq!(found.new.holdings[0].symbol, "NEWNAME.NS");
    save(&folder.saved(), &found).unwrap();
    assert!(asked.lock().unwrap().is_empty());
}

#[test]
fn a_sheet_without_text_is_no_second_table() {
    let sheet = |cells: &[&str]| {
        let row = FileRow {
            number: 1,
            cells: cells.iter().map(ToString::to_string).collect(),
        };
        vec![row]
    };
    let (full, blank) = (sheet(&["symbol", "roe"]), sheet(&["", "  "]));
    let found = only_table(vec![blank.clone(), full.clone(), Vec::new()]);
    assert_eq!(found, Some(full.clone()));
    assert_eq!(only_table(vec![blank]), Some(Vec::new()));
    assert_eq!(only_table(vec![full.clone(), full]), None);
}

#[test]
fn qualified_accepts_nse_bse_and_valid_amfi_codes_only() {
    let held = |symbol: &str| groww::Held {
        isin: String::new(),
        name: String::new(),
        symbol: Some(symbol.into()),
        quantity: dec!(1),
        average_price: Some(dec!(10)),
        unsure: None,
    };
    assert_eq!(qualified(&held("RELIANCE.NS")), Some("RELIANCE.NS"));
    assert_eq!(qualified(&held("RELIANCE.BO")), Some("RELIANCE.BO"));
    assert_eq!(qualified(&held("AAPL")), None);
    assert_eq!(qualified(&held("NSE:RELIANCE")), None);
    assert_eq!(qualified(&held("AMFI:abc")), None);
    assert_eq!(qualified(&held("AMFI:")), None);
    assert_eq!(qualified(&held("AMFI:12a3")), None);
    #[cfg(feature = "personal")]
    {
        assert_eq!(qualified(&held("AMFI:120503")), Some("AMFI:120503"));
        assert_eq!(qualified(&held("amfi:120503")), Some("amfi:120503"));
    }
    #[cfg(not(feature = "personal"))]
    {
        assert_eq!(qualified(&held("AMFI:120503")), None);
    }
}
