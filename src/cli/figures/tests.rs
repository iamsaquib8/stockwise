use super::{Kept, Loaded, Own, Sources, check, file, load, read};
use crate::cli::config::WorkspaceConfig;
use crate::cli::error::json_error;
use crate::cli::history::DAY_NS;
use async_trait::async_trait;
use chrono::NaiveDate;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use stockwise_engine::TomlStrategySpec;
use stockwise_types::{Bar, InstrumentId, Price, Split, SplitRatio, Tick, private_fs};
use stockwise_vault::{SegmentKind, Vault};
use stockwise_venues::edgar::Edgar;
use stockwise_venues::{History, MarketFeed, VenueError};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn day(text: &str) -> NaiveDate {
    text.parse().unwrap()
}

fn ns(text: &str) -> i64 {
    i64::from(day(text).to_epoch_days()) * DAY_NS
}

/// A price source that only knows one split of `MADE`: four for one on 2 June 2025. It counts how often it was asked. With a
/// 1 for the other value it does not know the split yet, with a 2 it does not answer, and with a 3 the ratio is not clear.
#[derive(Default)]
struct Feed(AtomicUsize, AtomicUsize);

#[async_trait]
impl MarketFeed for Feed {
    fn id(&self) -> &str {
        "test"
    }

    async fn fetch_quote(&self, _: &InstrumentId) -> Result<Tick, VenueError> {
        unreachable!()
    }

    async fn fetch_bars(
        &self,
        _: &InstrumentId,
        _: &str,
        _: usize,
    ) -> Result<Vec<Bar>, VenueError> {
        unreachable!()
    }

    async fn fetch_history(
        &self,
        id: &InstrumentId,
        _: &str,
        _: i64,
        _: i64,
    ) -> Result<History, VenueError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        let state = self.1.load(Ordering::Relaxed);
        if state == 2 {
            return Err(VenueError::Timeout("test".into()));
        }
        Ok(History {
            bars: Vec::new(),
            unofficial: None,
            dividends: Vec::new(),
            splits: (state != 1)
                .then(|| Split {
                    instrument: id.clone(),
                    ex_ns: ns("2025-06-02"),
                    ratio: SplitRatio::try_new(dec!(4), dec!(1)).filter(|_| state != 3),
                })
                .into_iter()
                .collect(),
            odd: Vec::new(),
            hours: None,
        })
    }
}

/// The SEC on this computer. With a 1 for `newest` it has the first report of `MADE`. With a 2 the second one is in the list
/// of filings only, with a 3 its figures are there too. A 4 and a 5 are the same for a correction from the same day, and a zero
/// means that it is down.
struct Sec {
    url: String,
    asked: Arc<Mutex<Vec<String>>>,
    newest: Arc<AtomicUsize>,
}

impl Sec {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (asked, newest) = (
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(AtomicUsize::new(1)),
        );
        let (log, number) = (Arc::clone(&asked), Arc::clone(&newest));
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = vec![0; 8192];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let path = request.split(' ').nth(1).unwrap_or_default().to_string();
                let number = number.load(Ordering::Relaxed);
                let body = (number > 0).then(|| said(&path, number)).flatten();
                log.lock().unwrap().push(path);
                let (status, body) = body.map_or((404, String::new()), |b| (200, b.to_string()));
                let status = if number == 0 { 403 } else { status };
                let reply = format!(
                    "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        Self { url, asked, newest }
    }

    fn edgar(&self) -> Edgar {
        Edgar::with_base_urls("Jo jo@example.com", &self.url, &self.url).unwrap()
    }

    /// What was asked since the last time, by the last part of each path.
    fn asked(&self) -> Vec<String> {
        let asked = std::mem::take(&mut *self.asked.lock().unwrap());
        let last = |path: String| path.trim_start_matches('/').to_string();
        asked.into_iter().map(last).collect()
    }
}

fn said(path: &str, newest: usize) -> Option<Value> {
    let filer = |kind: &str| {
        json!({ "entityType": kind, "sic": "3571", "sicDescription": "Computers", "filings": { "recent": {
            "form": ["10-K"], "accessionNumber": [(newest / 2 + 1).to_string()] } } })
    };
    Some(match path {
        "/files/company_tickers_exchange.json" => json!({
            "fields": ["cik", "name", "ticker", "exchange"],
            "data": [[1, "Made Up", "MADE", "NYSE"], [2, "A Fund", "FUND", "NYSE"], [3, "Class B", "CLS-B", "NYSE"]]
        }),
        "/submissions/CIK0000000001.json" | "/submissions/CIK0000000003.json" => filer("operating"),
        "/submissions/CIK0000000002.json" => filer("other"),
        "/api/xbrl/companyfacts/CIK0000000001.json" => {
            let year = |year: i32, value: f64| {
                json!({ "start": format!("{year}-01-01"), "end": format!("{year}-12-31"),
                    "filed": format!("{}-02-10", year + 1), "val": value })
            };
            let at = |value: f64, later: f64| {
                let of = |end: &str, filed: &str, number: &str, value: f64| json!({ "end": end, "filed": filed, "accn": number, "val": value });
                let mut all = vec![of("2024-12-31", "2025-02-10", "1", value)];
                if newest >= 3 {
                    all.push(of("2025-06-30", "2025-08-02", "2", later));
                }
                if newest == 5 {
                    all.push(of("2025-06-30", "2025-08-02", "3", 2.0 * later));
                }
                json!({ "units": { "USD": all } })
            };
            let years = json!({ "units": { "USD": [year(2023, 100.0), year(2024, 120.0)] } });
            json!({ "facts": {
                "us-gaap": { "Revenues": years, "NetIncomeLoss": years, "StockholdersEquity": at(600.0, 600.0),
                    "LongTermDebt": at(300.0, 150.0) },
                "dei": { "EntityCommonStockSharesOutstanding": { "units": { "shares": [
                    { "end": "2025-02-01", "filed": "2025-02-10", "val": 30.0 }] } } }
            } })
        }
        _ => return None,
    })
}

struct Folder(PathBuf, Vault);

impl Folder {
    fn new(tag: &str) -> Self {
        let name = format!("stockwise-figures-{tag}-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        private_fs::create_dir_all(&dir).unwrap();
        let vault = Vault::open(&dir.join("vault")).unwrap();
        Self(dir, vault)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn bar(symbol: &str, on: &str, close: Decimal) -> Bar {
    let price = Price::try_new(close).unwrap();
    Bar {
        instrument: symbol.parse().unwrap(),
        open_ts_ns: ns(on) + DAY_NS * 29 / 48,
        close_ts_ns: ns(on) + DAY_NS * 21 / 24,
        open: price,
        high: price,
        low: price,
        close: price,
        volume: dec!(1000),
    }
}

fn spec(condition: &str) -> TomlStrategySpec {
    let text =
        format!("name = 'x'\nkind = 'rebalance'\nevery = 'month'\nhold_if = ['{condition}']");
    TomlStrategySpec::from_toml(&text).unwrap()
}

const SIZED: &str = "market_cap + roe + revenue_growth + debt_to_equity > 0";

async fn loaded(
    folder: &Folder,
    sec: &Sec,
    feed: &Feed,
    symbols: &[&str],
    now: &str,
) -> (TomlStrategySpec, Loaded) {
    let ids: Vec<InstrumentId> = symbols.iter().map(|s| s.parse().unwrap()).collect();
    let edgar = sec.edgar();
    let own = Own::default();
    let sources = Sources {
        feed,
        edgar: Some(&edgar),
        own: &own,
        cache: Some(folder.0.join("cache")),
        now_ns: ns(now),
    };
    let shares = ids.iter().map(|id| (id, &[][..], &folder.1));
    load(spec(SIZED), SegmentKind::Bars1d, shares, &sources)
        .await
        .unwrap()
}

/// The figure `name` of `MADE` on a day on which it closed at 10.
fn figure(spec: &TomlStrategySpec, name: &str, on: &str) -> Option<f64> {
    let bar = bar("MADE", on, dec!(10));
    let figures = spec.figures.as_ref().unwrap();
    figures
        .sourced(&bar.instrument, name, &bar)
        .map(|(value, _)| value)
}

#[tokio::test]
async fn figures_count_from_the_day_after_the_filing_and_know_the_splits() {
    let (folder, sec, feed) = (Folder::new("count"), Sec::start().await, Feed::default());
    let (spec, about) = loaded(
        &folder,
        &sec,
        &feed,
        &["MADE", "FUND", "CLS.B", "INFY.NS", "^GSPC"],
        "2025-08-01",
    )
    .await;
    assert_eq!(figure(&spec, "roe", "2025-02-10"), None);
    assert_eq!(figure(&spec, "roe", "2025-02-11"), Some(0.2));
    assert_eq!(figure(&spec, "debt_to_equity", "2025-02-11"), Some(0.5));
    assert!((figure(&spec, "revenue_growth", "2025-02-11").unwrap() - 0.2).abs() < 1e-12);
    // Saved prices are in the shares after the split, so the 30 shares are 120 of them, also before it.
    assert_eq!(figure(&spec, "market_cap", "2025-03-03"), Some(1200.0));
    assert_eq!(figure(&spec, "earnings_yield", "2025-07-01"), Some(0.1));
    assert_eq!(figure(&spec, "book_yield", "2025-07-01"), Some(0.5));
    // Nobody reported for more than a year.
    assert_eq!(figure(&spec, "roe", "2026-03-31"), None);

    let why: Vec<(String, &str)> = (about.no_figures.iter())
        .map(|(id, why)| (id.symbol().to_string(), why.as_str()))
        .collect();
    assert_eq!(
        why,
        [
            (
                "CLS.B".to_string(),
                "the SEC has no figures of it that can be used"
            ),
            (
                "INFY.NS".to_string(),
                "there is no free source for it; load a file with `stockwise screen figures import`"
            ),
        ]
    );
    assert!(
        about.warnings()[0].starts_with("no company figures of "),
        "{:?}",
        about.warnings()
    );
}

#[tokio::test]
async fn the_sec_is_asked_for_the_long_answer_only_after_a_new_report() {
    let (folder, sec, feed) = (Folder::new("cache"), Sec::start().await, Feed::default());
    let list = "files/company_tickers_exchange.json";
    let (filer, facts) = (
        "submissions/CIK0000000001.json",
        "api/xbrl/companyfacts/CIK0000000001.json",
    );
    loaded(&folder, &sec, &feed, &["MADE"], "2025-08-01").await;
    assert_eq!(sec.asked(), [list, filer, facts]);
    // The same day, and then the day after.
    loaded(&folder, &sec, &feed, &["MADE"], "2025-08-01").await;
    assert_eq!(sec.asked(), [""; 0]);
    // The prices can know a new split at any time, so this is asked each time.
    assert_eq!(feed.0.load(Ordering::Relaxed), 2);
    loaded(&folder, &sec, &feed, &["MADE"], "2025-08-02").await;
    assert_eq!(sec.asked(), [filer]);
    sec.newest.store(3, Ordering::Relaxed);
    loaded(&folder, &sec, &feed, &["MADE"], "2025-08-03").await;
    assert_eq!(sec.asked(), [filer, facts]);

    // While it refuses, nothing old is taken for today.
    sec.newest.store(0, Ordering::Relaxed);
    let (spec, about) = loaded(&folder, &sec, &feed, &["MADE"], "2025-08-20").await;
    assert_eq!(figure(&spec, "roe", "2025-08-19"), None);
    assert!(
        about.no_figures[0].1.contains("check `sec_contact`"),
        "{about:?}"
    );
    let kept: Option<Kept> = read(file(Some(&folder.0.join("cache")), "1.json"));
    assert_eq!(kept.unwrap().filer.newest.as_deref(), Some("2"));
}

#[tokio::test]
async fn a_report_whose_figures_come_later_is_asked_for_again() {
    let (folder, sec, feed) = (Folder::new("ahead"), Sec::start().await, Feed::default());
    let (filer, facts) = (
        "submissions/CIK0000000001.json",
        "api/xbrl/companyfacts/CIK0000000001.json",
    );
    let debt = |spec: &TomlStrategySpec| figure(spec, "debt_to_equity", "2025-08-03");
    loaded(&folder, &sec, &feed, &["MADE"], "2025-08-01").await;
    sec.asked();
    // Listed, and its figures are not there yet.
    sec.newest.store(2, Ordering::Relaxed);
    let (spec, _) = loaded(&folder, &sec, &feed, &["MADE"], "2025-08-03").await;
    assert_eq!(sec.asked(), [filer, facts]);
    assert_eq!(debt(&spec), Some(0.5));
    // Not again on the same day.
    loaded(&folder, &sec, &feed, &["MADE"], "2025-08-03").await;
    assert_eq!(sec.asked(), [""; 0]);
    sec.newest.store(3, Ordering::Relaxed);
    let (spec, _) = loaded(&folder, &sec, &feed, &["MADE"], "2025-08-04").await;
    assert_eq!(sec.asked(), [filer, facts]);
    assert_eq!(debt(&spec), Some(0.25));
    // From then on the short answer is enough.
    loaded(&folder, &sec, &feed, &["MADE"], "2025-08-05").await;
    assert_eq!(sec.asked(), [filer]);

    // A correction from the same day is another filing.
    let worth = |spec: &TomlStrategySpec| figure(spec, "book_yield", "2025-08-03");
    for (newest, on, expected) in [(4, "2025-08-06", 0.5), (5, "2025-08-07", 1.0)] {
        sec.newest.store(newest, Ordering::Relaxed);
        let (spec, _) = loaded(&folder, &sec, &feed, &["MADE"], on).await;
        assert_eq!(sec.asked(), [filer, facts], "{on}");
        assert_eq!(worth(&spec), Some(expected), "{on}");
    }
    loaded(&folder, &sec, &feed, &["MADE"], "2025-08-08").await;
    assert!(!sec.asked().contains(&facts.to_string()));
}

#[tokio::test]
async fn a_split_counts_at_once_also_with_kept_reports() {
    let (folder, sec, feed) = (Folder::new("split"), Sec::start().await, Feed::default());
    feed.1.store(1, Ordering::Relaxed);
    let (spec, _) = loaded(&folder, &sec, &feed, &["MADE"], "2025-06-02").await;
    assert_eq!(figure(&spec, "market_cap", "2025-06-02"), Some(300.0));
    sec.asked();
    feed.1.store(0, Ordering::Relaxed);
    let (spec, _) = loaded(&folder, &sec, &feed, &["MADE"], "2025-06-02").await;
    assert_eq!(sec.asked(), [""; 0]);
    assert_eq!(figure(&spec, "market_cap", "2025-06-02"), Some(1200.0));
}

#[tokio::test]
async fn a_company_without_known_splits_has_a_reason_and_its_other_figures() {
    let (folder, sec, feed) = (
        Folder::new("no-splits"),
        Sec::start().await,
        Feed::default(),
    );
    let id: InstrumentId = "MADE".parse().unwrap();
    for (state, why) in [
        (
            2,
            "nobody said whether it was split: Yahoo Finance did not answer in time. Try again later",
        ),
        (3, "the ratio of its split on 2025-06-02 is not clear"),
    ] {
        feed.1.store(state, Ordering::Relaxed);
        let (spec, about) = loaded(&folder, &sec, &feed, &["MADE"], "2025-08-01").await;
        for name in ["market_cap", "earnings_yield", "book_yield"] {
            assert_eq!(figure(&spec, name, "2025-07-01"), None, "{name}");
        }
        assert_eq!(figure(&spec, "roe", "2025-07-01"), Some(0.2));
        // A test says it in a warning, and a screen in the row.
        let said = about.warnings();
        assert!(said.len() == 1 && said[0].contains(why), "{said:?}");
        let known = spec.figures.as_ref().unwrap();
        assert!(known.unknown(&id).unwrap().contains(why));
    }
}

#[test]
fn nobody_is_asked_without_a_contact() {
    let ids = |names: &[&str]| -> Vec<InstrumentId> {
        names.iter().map(|n| n.parse().unwrap()).collect()
    };
    let us = ids(&["INFY.NS", "AAPL"]);
    let none = Own::default();
    let refused = check(&spec("roe > 0.1"), &us, None, &none).unwrap_err();
    assert!(json_error(&refused).contains("\"invalid_input\""));
    assert!(refused.to_string().contains("sec_contact = "), "{refused}");
    check(&spec("roe > 0.1"), &us, Some("jo@example.com"), &none).unwrap();
    check(
        &spec("roe > 0.1"),
        &ids(&["INFY.NS", "^GSPC", "BTC-USD"]),
        None,
        &none,
    )
    .unwrap();
    check(&spec("dividend_yield > 0.1"), &us, None, &none).unwrap();

    let read = |text: &str| WorkspaceConfig::load_from_str(text);
    let cfg = read("sec_contact = \" Jo jo@example.com \"").unwrap();
    assert_eq!(cfg.sec_contact.as_deref(), Some("Jo jo@example.com"));
    assert_eq!(read("").unwrap().sec_contact, None);
    let refused = read("sec_contact = \"Jo\"").unwrap_err().to_string();
    assert!(
        refused.contains("sec_contact needs a mail address"),
        "{refused}"
    );
}

#[tokio::test]
async fn a_basket_is_not_sold_because_the_sec_does_not_answer() {
    let (folder, sec, feed) = (Folder::new("down"), Sec::start().await, Feed::default());
    let id = |text: &str| -> InstrumentId { text.parse().unwrap() };
    let (made, class_b) = (id("MADE"), id("CLS.B"));
    // One that the SEC has no figures of will not have any tomorrow either, so nobody waits for it.
    let names = ["MADE", "CLS.B"];
    let (_, about) = loaded(&folder, &sec, &feed, &names, "2025-08-01").await;
    assert_eq!(about.no_figures.len(), 1);
    about
        .ensure_answers(&[made.clone(), class_b.clone()], 2)
        .unwrap();

    sec.newest.store(0, Ordering::Relaxed);
    let (_, about) = loaded(&folder, &sec, &feed, &["MADE", "INFY.NS"], "2025-08-03").await;
    assert_eq!(about.no_answer, std::slice::from_ref(&made));
    // Others are chosen without one that is not held, as with a late price.
    about.ensure_answers(&[id("INFY.NS")], 2).unwrap();
    let said = about.ensure_answers(&[made], 2).unwrap_err().to_string();
    assert!(
        said.contains("MADE, which is held, are not known: the SEC refused to answer")
            && said.contains("Nothing was decided"),
        "{said}"
    );
    // The price source did not say whether it was split. A split without a clear ratio will have none tomorrow either.
    sec.newest.store(1, Ordering::Relaxed);
    feed.1.store(2, Ordering::Relaxed);
    let held = [id("MADE")];
    let (_, about) = loaded(&folder, &sec, &feed, &["MADE", "CLS.B"], "2025-08-04").await;
    let said = about.ensure_answers(&held, 2).unwrap_err().to_string();
    assert!(said.contains("nobody said whether it was split"), "{said}");
    about.ensure_answers(&[], 2).unwrap();
    feed.1.store(3, Ordering::Relaxed);
    let (_, about) = loaded(&folder, &sec, &feed, &["MADE", "CLS.B"], "2025-08-04").await;
    assert_eq!((about.no_size.len(), about.no_answer.len()), (1, 0));
    about.ensure_answers(&held, 2).unwrap();
    sec.newest.store(0, Ordering::Relaxed);

    // With no answer at all there is nothing to choose from.
    let (_, about) = loaded(&folder, &sec, &feed, &["MADE"], "2025-08-05").await;
    assert!(about.ensure_answers(&[], 1).is_err());
}

#[test]
fn reverse_split_multiplies_before_dividing() {
    let splits = [(day("2025-06-02"), dec!(1), dec!(3))];
    assert_eq!(
        super::split_adjusted(day("2025-02-01"), dec!(300), &splits),
        Some(dec!(100))
    );
    // A split on or before the share-count day does not apply again.
    assert_eq!(
        super::split_adjusted(day("2025-06-02"), dec!(300), &splits),
        Some(dec!(300))
    );
}
