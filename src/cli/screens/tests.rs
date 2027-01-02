use super::{
    About, CheckArgs, List, ScreenCommand, Screened, check, day_without_price, for_holdings, lists,
    log_path, may_write, one_table, output, score, screen, tables, write_list,
};
use crate::cli::config::WorkspaceConfig;
use crate::cli::figures::{Own, Sources};
use crate::cli::history::{DAY_NS, day_of};
use crate::cli::symbol_file::SymbolFile;
use crate::cli::{Cli, Command};
use async_trait::async_trait;
use chrono::{DateTime, Datelike, NaiveDate, Weekday};
use clap::Parser;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::json;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use stockwise_bus::holidays::ExtraDays;
use stockwise_engine::screen::{days_to_sell, usual_turnover};
use stockwise_engine::{
    KeptAs, ListKind, PriceList, SavedScreen, ScreenLog, Status, TomlStrategySpec,
};
use stockwise_types::{
    Bar, Dividend, InstrumentId, Price, Qty, QuoteUnit, SessionState, StartingCash, Tick,
    private_fs,
};
use stockwise_vault::Vault;
use stockwise_venues::{History, MarketFeed, VenueError};

const HOUR_NS: i64 = 3_600 * 1_000_000_000;
const FIRST: &str = "2025-06-02";

/// Symbols whose last close is not official yet.
const EARLY: [&str; 2] = ["SOON", "^IXIC"];

/// A price source in memory.
struct Feed(Vec<Bar>, Vec<Dividend>);

#[async_trait]
impl MarketFeed for Feed {
    fn id(&self) -> &str {
        "test"
    }

    async fn fetch_quote(&self, id: &InstrumentId) -> Result<Tick, VenueError> {
        let bar = self.0.iter().rfind(|bar| bar.instrument == *id);
        let bar = bar.ok_or_else(|| VenueError::NotFound("test".into()))?;
        Ok(Tick {
            instrument: bar.instrument.clone(),
            ts_ns: bar.close_ts_ns,
            last: bar.close,
            size: Qty::ZERO,
            bid: None,
            ask: None,
            session: SessionState::Regular,
        })
    }

    async fn fetch_bars(
        &self,
        _: &InstrumentId,
        _: &str,
        _: usize,
    ) -> Result<Vec<Bar>, VenueError> {
        unreachable!()
    }

    fn has_dividends(&self, id: &InstrumentId) -> bool {
        !id.symbol().starts_with('^')
    }

    async fn fetch_history(
        &self,
        id: &InstrumentId,
        _: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<History, VenueError> {
        if !self.0.iter().any(|bar| bar.instrument == *id) {
            return Err(VenueError::NotFound("test".into()));
        }
        let asked = |b: &&Bar| b.instrument == *id && (from_ns..=to_ns).contains(&b.open_ts_ns);
        let paid = self
            .1
            .iter()
            .filter(|d| d.instrument == *id && (from_ns..=to_ns).contains(&d.ex_ns));
        let mut bars: Vec<Bar> = self.0.iter().filter(asked).cloned().collect();
        // The close of the last day of these two is not out yet.
        let newest = self.0.iter().rfind(|bar| bar.instrument == *id);
        let late = EARLY.contains(&id.symbol()) && bars.last() == newest;
        let unofficial = late.then(|| bars.pop()).flatten();
        Ok(History {
            bars,
            unofficial,
            dividends: paid.cloned().collect(),
            splits: Vec::new(),
            odd: Vec::new(),
            hours: None,
        })
    }
}

struct Folder(PathBuf);

impl Folder {
    fn new(tag: &str) -> Self {
        let name = format!("stockwise-screen-{tag}-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        private_fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn write(&self, name: &str, text: &str) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, text).unwrap();
        path
    }

    fn log(&self) -> PathBuf {
        self.0.join("screens.db")
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn at(time: &str) -> i64 {
    let time = DateTime::parse_from_rfc3339(time).unwrap();
    time.timestamp_nanos_opt().unwrap()
}

/// Weekdays from [`FIRST`] to `last`. The price begins at 100 and changes by `step` a day.
fn series(symbol: &str, last: &str, step: Decimal, volume: i64) -> Vec<Bar> {
    let id: InstrumentId = symbol.parse().unwrap();
    let (open, hours) = if id.is_indian_market() {
        (15 * HOUR_NS / 4, 25 * HOUR_NS / 4)
    } else {
        (29 * HOUR_NS / 2, 13 * HOUR_NS / 2)
    };
    let midnight = |day: &str| at(&format!("{day}T00:00:00Z"));
    let days = (midnight(FIRST)..=midnight(last)).step_by(usize::try_from(DAY_NS).unwrap());
    let is_open = |day: &i64| {
        !matches!(
            DateTime::from_timestamp_nanos(*day).weekday(),
            Weekday::Sat | Weekday::Sun
        )
    };
    let mut close = dec!(100);
    days.filter(is_open)
        .map(|day| {
            close += step;
            let price = Price::try_new(close).unwrap();
            Bar {
                instrument: id.clone(),
                open_ts_ns: day + open,
                close_ts_ns: day + open + hours - 1,
                open: price,
                high: price,
                low: price,
                close: price,
                volume: Decimal::from(volume),
            }
        })
        .collect()
}

const RULE: &str = "top = 2\nkeep = 3\nrank_by = 'return(20)'\nhold_if = ['close > sma(50)']";

fn spec(body: &str) -> TomlStrategySpec {
    let text = format!("name = 'growth'\nkind = 'rebalance'\nevery = 'month'\n{body}");
    TomlStrategySpec::from_toml(&text).unwrap()
}

fn list(symbols: &[&str]) -> List {
    List {
        name: "my-list.txt".into(),
        kind: Some(ListKind::File),
        ids: symbols.iter().map(|s| s.parse().unwrap()).collect(),
        file: None,
    }
}

/// Four US shares that rise at different speeds, one that falls, and the index, up to `last`.
fn us(last: &str) -> Vec<Bar> {
    [
        series("SLOW", last, dec!(0.1), 1000),
        series("FAST", last, dec!(2), 1000),
        series("MID", last, dec!(1), 1000),
        series("SINKS", last, dec!(-0.2), 1000),
        series("^GSPC", last, dec!(0.3), 1000),
    ]
    .concat()
}

const US: [&str; 4] = ["SLOW", "FAST", "MID", "SINKS"];

async fn screened(
    folder: &Folder,
    bars: Vec<Bar>,
    now: &str,
    spec: &TomlStrategySpec,
    lists: &[List],
    log: Option<&Path>,
) -> anyhow::Result<Vec<Screened>> {
    screened_and_saved(folder, bars, now, spec, lists, (log, true)).await
}

async fn screened_and_saved(
    folder: &Folder,
    bars: Vec<Bar>,
    now: &str,
    spec: &TomlStrategySpec,
    lists: &[List],
    (log, save): (Option<&Path>, bool),
) -> anyhow::Result<Vec<Screened>> {
    let vault = Vault::open(&folder.0.join("vault")).unwrap();
    let cash = StartingCash::default();
    let about = About {
        holidays: &ExtraDays::default(),
        edgar: None,
        own: &Own::default(),
        cache: None,
        amount: None,
        cash: &cash,
        log,
        save,
    };
    check(spec, lists)?;
    let now_ns = at(now);
    let paid = Dividend {
        instrument: "FAST".parse().unwrap(),
        ex_ns: at("2026-01-06T14:30:00Z"),
        amount: dec!(40),
    };
    let bars = bars
        .into_iter()
        .filter(|b| b.close_ts_ns <= now_ns)
        .collect();
    let feed = Feed(bars, vec![paid]);
    Ok(screen(&feed, &vault, spec, lists, &about, &|| now_ns)
        .await?
        .0)
}

fn results(one: &Screened) -> Vec<(&str, Status, Option<usize>)> {
    let rows = one.screen.rows.iter();
    rows.map(|row| (row.symbol.symbol(), row.status, row.place))
        .collect()
}

#[tokio::test]
async fn a_list_is_judged_saved_and_compared_with_the_day_before() {
    let folder = Folder::new("saved");
    let (log, lists) = (folder.log(), [list(&US)]);
    let friday = "2026-03-06T22:00:00Z";
    let first = screened(
        &folder,
        us("2026-03-06"),
        friday,
        &spec(RULE),
        &lists,
        Some(&log),
    )
    .await
    .unwrap();
    assert_eq!(
        results(&first[0]),
        [
            ("FAST", Status::Chosen, Some(1)),
            ("MID", Status::Chosen, Some(2)),
            ("SLOW", Status::NoRoom, Some(3)),
            ("SINKS", Status::Out, None),
        ]
    );
    assert_eq!(first[0].screen.day.to_string(), "2026-03-06");
    assert_eq!((first[0].since, first[0].saved), (None, Ok(KeptAs::New)));
    assert_eq!(first[0].screen.amount, Some(dec!(50000)));
    let why = &first[0].screen.rows[3].why;
    assert!(
        why.starts_with("`close > sma(50)` does not hold (close "),
        "{why}"
    );

    // On Monday SLOW jumps to the first place, and MID stays on the third.
    let mut bars = us("2026-03-09");
    let slow = bars
        .iter_mut()
        .rfind(|b| b.instrument.symbol() == "SLOW")
        .unwrap();
    for price in [
        &mut slow.open,
        &mut slow.high,
        &mut slow.low,
        &mut slow.close,
    ] {
        *price = Price::try_new(dec!(900)).unwrap();
    }
    let monday = "2026-03-09T22:00:00Z";
    let second = screened(
        &folder,
        bars.clone(),
        monday,
        &spec(RULE),
        &lists,
        Some(&log),
    )
    .await
    .unwrap();
    assert_eq!(
        results(&second[0]),
        [
            ("SLOW", Status::NoRoom, Some(1)),
            ("FAST", Status::Chosen, Some(2)),
            ("MID", Status::Stays, Some(3)),
            ("SINKS", Status::Out, None),
        ]
    );
    assert_eq!(second[0].since.unwrap().to_string(), "2026-03-06");

    // The same rule without `keep` is another rule, without a screen before it.
    let other = spec("top = 2\nrank_by = 'return(20)'\nhold_if = ['close > sma(50)']");
    let other = screened(&folder, bars.clone(), monday, &other, &lists, Some(&log))
        .await
        .unwrap();
    assert_eq!(other[0].since, None);
    let again = screened(&folder, bars, monday, &spec(RULE), &lists, Some(&log))
        .await
        .unwrap();
    assert_eq!(again[0].saved, Ok(KeptAs::Same));
    let saved = ScreenLog::open_existing(&log)
        .unwrap()
        .unwrap()
        .screens()
        .unwrap();
    assert_eq!(saved.len(), 3);
    assert_eq!(saved[2], first[0].screen);
}

#[tokio::test]
async fn without_saving_the_choice_is_the_same_and_no_file_is_made() {
    let folder = Folder::new("no-log");
    let (log, lists) = (folder.log(), [list(&US)]);
    let rule = spec("top = 1\nkeep = 2\nrank_by = 'return(20)'");
    let friday = "2026-03-06T22:00:00Z";
    let unsaved = Some(&*log);
    let first = screened_and_saved(
        &folder,
        us("2026-03-06"),
        friday,
        &rule,
        &lists,
        (unsaved, false),
    );
    let first = first.await.unwrap();
    assert_eq!(first[0].saved, Err("because of `--no-log`"));
    assert!(!log.exists());

    let held = screened(&folder, us("2026-03-06"), friday, &rule, &lists, Some(&log));
    let held = held.await.unwrap();
    let best = held[0].screen.rows[0].symbol.symbol().to_string();
    // On Monday another one is the best, and the old one is on the second place.
    let mut bars = us("2026-03-09");
    let slow = bars.iter_mut().rfind(|b| b.instrument.symbol() == "SLOW");
    let slow = slow.unwrap();
    let high = Price::try_new(dec!(900)).unwrap();
    (slow.open, slow.high, slow.low, slow.close) = (high, high, high, high);
    let monday = "2026-03-09T22:00:00Z";
    let second = screened_and_saved(&folder, bars, monday, &rule, &lists, (unsaved, false)).await;
    let second = second.unwrap();
    let rows = results(&second[0]);
    assert_eq!(rows[0], ("SLOW", Status::NoRoom, Some(1)));
    assert_eq!(rows[1], (best.as_str(), Status::Stays, Some(2)));
    assert_eq!(second[0].since.unwrap().to_string(), "2026-03-06");
    let saved = ScreenLog::open_existing(&log).unwrap().unwrap();
    assert_eq!(saved.screens().unwrap().len(), 1);
}

#[tokio::test]
async fn each_currency_has_places_of_its_own() {
    let folder = Folder::new("currencies");
    let last = "2026-03-06";
    let bars = [
        us(last),
        series("AAA.NS", last, dec!(3), 1000),
        series("^NSEI", last, dec!(0.1), 1000),
    ]
    .concat();
    let mixed = [list(&["FAST", "AAA.NS", "SLOW"])];
    let now = "2026-03-06T22:00:00Z";
    let found = screened(&folder, bars.clone(), now, &spec(RULE), &mixed, None)
        .await
        .unwrap();
    let all: Vec<_> = found
        .iter()
        .map(|one| (one.screen.currency.code(), results(one)))
        .collect();
    let chosen = |symbol, place| (symbol, Status::Chosen, Some(place));
    assert_eq!(
        all,
        [
            ("INR", vec![chosen("AAA.NS", 1)]),
            ("USD", vec![chosen("FAST", 1), chosen("SLOW", 2)]),
        ]
    );

    let said = screened(
        &folder,
        bars.clone(),
        now,
        &spec("hold_if = ['close > 100']"),
        &mixed,
        None,
    )
    .await
    .err()
    .unwrap()
    .to_string();
    assert!(
        said.contains("`close > 100` compares money") && said.contains("INR and USD"),
        "{said}"
    );
    // An amount for each currency: 1,000 shares at about 700 and 500.
    let limit = spec("min_turnover = { INR = '600000', USD = '900000' }");
    let found = screened(&folder, bars, now, &limit, &mixed, None)
        .await
        .unwrap();
    assert_eq!(found[0].screen.rows[0].status, Status::Chosen);
    assert!(
        found[1]
            .screen
            .rows
            .iter()
            .all(|row| row.status == Status::Out)
    );
}

#[tokio::test]
async fn a_symbol_without_prices_has_no_answer_and_its_line() {
    let folder = Folder::new("missing");
    let path = folder.write("mine.txt", "FAST\nNOSUCH\nSHORT\n");
    let file = SymbolFile::read(&path).unwrap();
    let lists = [List {
        name: "mine.txt".into(),
        kind: Some(ListKind::File),
        ids: file.ids(),
        file: Some(file),
    }];
    let mut bars = us("2026-03-06");
    let short = series("SHORT", "2026-03-06", dec!(1), 1000);
    bars.extend_from_slice(&short[short.len() - 30..]);
    let found = screened(
        &folder,
        bars,
        "2026-03-06T22:00:00Z",
        &spec(RULE),
        &lists,
        None,
    )
    .await
    .unwrap();
    let row = |symbol: &str| {
        found[0]
            .screen
            .rows
            .iter()
            .find(|r| r.symbol.symbol() == symbol)
            .unwrap()
    };
    assert_eq!(row("NOSUCH").status, Status::NoAnswer);
    assert!(
        row("NOSUCH").why.starts_with("line 2 of `mine.txt`: "),
        "{}",
        row("NOSUCH").why
    );
    assert_eq!(row("NOSUCH").close, None);
    assert_eq!(row("SHORT").why, "not known: `sma(50)`");
}

#[tokio::test]
async fn dividends_are_loaded_for_a_rule_that_names_them() {
    let folder = Folder::new("dividends");
    let last = "2026-06-12";
    let bars = us(last);
    let rule = spec("hold_if = ['dividend_yield > 0.03']");
    let lists = [list(&["FAST", "SLOW", "^GSPC"])];
    let found = screened(&folder, bars, "2026-06-12T22:00:00Z", &rule, &lists, None)
        .await
        .unwrap();
    let row = |symbol: &str| {
        found[0]
            .screen
            .rows
            .iter()
            .find(|r| r.symbol.symbol() == symbol)
            .unwrap()
    };
    // 40 on a close of 640.
    assert_eq!(row("FAST").status, Status::Chosen, "{}", row("FAST").why);
    assert!(
        row("SLOW").why.contains("(dividend_yield 0)"),
        "{}",
        row("SLOW").why
    );
    assert_eq!(row("^GSPC").status, Status::DoesNotApply);
    let text = output::human(&found, &rule, false);
    assert!(
        text.contains("1 of 3 symbols chosen, 1 passed, and it does not apply to 1."),
        "{text}"
    );
}

#[tokio::test]
async fn a_symbol_that_the_rule_only_looks_at_has_to_be_as_new_as_the_list() {
    let folder = Folder::new("looked-at");
    let now = "2026-03-06T22:00:00Z";
    let rule = spec("hold_if = ['return(20) > return(20) of ^DJI']");
    let lists = [list(&US)];
    let with = |last: &str| [us("2026-03-06"), series("^DJI", last, dec!(0.3), 1000)].concat();
    let found = screened(&folder, with("2026-03-06"), now, &rule, &lists, None)
        .await
        .unwrap();
    assert_eq!(
        found[0].screen.rows.len(),
        4,
        "the index is not in the list"
    );
    let chosen: Vec<&str> = (results(&found[0]).into_iter())
        .filter(|(_, status, _)| *status == Status::Chosen)
        .map(|(symbol, ..)| symbol)
        .collect();
    assert_eq!(chosen, ["FAST", "MID"]);
    let other = Folder::new("looked-at-old");
    let old = screened(&other, with("2026-03-05"), now, &rule, &lists, None).await;
    let said = old.err().unwrap().to_string();
    assert!(
        said.contains("the rules look at ^DJI") && said.contains("no price for 6 Mar 2026"),
        "{said}"
    );
}

#[tokio::test]
async fn a_late_price_from_another_market_is_not_passed_over() {
    let now = "2026-03-06T22:00:00Z";
    let us_list = [list(&["FAST", "SLOW"])];
    let indian = [list(&["AAA.NS"])];
    let of_nifty = spec("hold_if = ['return(20) > return(20) of ^NSEI']");
    let of_index = spec("hold_if = ['return(20) > return(20) of ^GSPC']");
    let bars = |other: &str, last: &str| {
        let own = [
            us("2026-03-06"),
            series("AAA.NS", "2026-03-06", dec!(1), 1000),
        ];
        let index = ["^NSEI", "^DJI"].map(|id| {
            let last = if id == other { last } else { "2026-03-06" };
            series(id, last, dec!(0.1), 1000)
        });
        [own.concat(), index.concat()].concat()
    };
    // No share of the list trades in Mumbai, so only the calendar says that Friday is missing.
    let folder = Folder::new("abroad");
    let late = bars("^NSEI", "2026-03-05");
    let late = screened(&folder, late, now, &of_nifty, &us_list, None).await;
    let said = late.err().unwrap().to_string();
    assert!(
        said.contains("^NSEI") && said.contains("no price for 6 Mar 2026"),
        "{said}"
    );
    let folder = Folder::new("abroad-there");
    let there = bars("^NSEI", "2026-03-06");
    screened(&folder, there, now, &of_nifty, &us_list, None)
        .await
        .unwrap();

    // The holidays of New York in 2026 are not known here, so it can be one. The user hears of it.
    let folder = Folder::new("abroad-unknown");
    let mut late = bars("", "");
    let friday = at("2026-03-06T00:00:00Z");
    late.retain(|bar| bar.instrument.symbol() != "^GSPC" || bar.open_ts_ns < friday);
    let found = screened(&folder, late, now, &of_index, &indian, None)
        .await
        .unwrap();
    assert!(found[0].screen.rows[0].close.is_some());
}

#[test]
fn a_missing_day_is_told_from_a_holiday() {
    let day = |text: &str| text.parse::<NaiveDate>().unwrap();
    let missing = |id: &str, last: &str, now: &str| {
        let (id, none) = (id.parse().unwrap(), ExtraDays::default());
        day_without_price(&id, Some(day(last)), at(now), &none)
    };
    // Tuesday evening in New York, with the price of Monday.
    let evening = "2027-01-05T22:30:00Z";
    for id in ["^GSPC", "^DJI", "AAPL"] {
        assert_eq!(
            missing(id, "2027-01-04", evening),
            Some((day("2027-01-05"), true)),
            "{id}"
        );
        assert_eq!(missing(id, "2027-01-05", evening), None);
        // While it trades, and shortly after the close, the day before is the newest.
        assert_eq!(missing(id, "2027-01-04", "2027-01-05T18:00:00Z"), None);
        assert_eq!(missing(id, "2027-01-04", "2027-01-05T21:10:00Z"), None);
    }
    // Monday, 18 January, is a holiday in New York, and 26 January one in Mumbai.
    assert_eq!(missing("^GSPC", "2027-01-15", "2027-01-18T23:00:00Z"), None);
    assert_eq!(missing("^NSEI", "2027-01-25", "2027-01-26T15:00:00Z"), None);
    assert_eq!(
        missing("^NSEI", "2027-01-22", "2027-01-26T15:00:00Z"),
        Some((day("2027-01-25"), true))
    );
    // For 2026 only those of India are known here.
    let friday = "2026-03-06T22:30:00Z";
    assert_eq!(
        missing("^GSPC", "2026-03-05", friday),
        Some((day("2026-03-06"), false))
    );
    assert_eq!(
        missing("^NSEI", "2026-03-05", friday),
        Some((day("2026-03-06"), true))
    );
    assert_eq!(missing("BTC-USD", "2026-03-01", friday), None);
    // India closes at 15:30, and its official close and free prices take the same half hour: until 16:00, 10:30 in UTC.
    let wednesday = Some((day("2027-01-06"), true));
    assert_eq!(missing("^NSEI", "2027-01-05", "2027-01-06T10:29:00Z"), None);
    assert_eq!(
        missing("^NSEI", "2027-01-05", "2027-01-06T10:30:00Z"),
        wednesday
    );
    // A session with hours of its own is over after them, and not at the usual time.
    let text = "[[holidays]]\nmarket = \"India\"\ndate = \"2027-10-29\"\nname = \"Evening\"\nsession = true\n\
                open = \"18:00\"\nclose = \"19:00\"\n";
    let own = WorkspaceConfig::load_from_str(text).unwrap().holidays;
    let evening = |now: &str| {
        let last = Some(day("2027-10-28"));
        day_without_price(&"^NSEI".parse().unwrap(), last, at(now), &own)
    };
    assert_eq!(evening("2027-10-29T11:30:00Z"), None);
    assert_eq!(evening("2027-10-29T13:59:00Z"), None);
    assert_eq!(
        evening("2027-10-29T14:00:00Z"),
        Some((day("2027-10-29"), true))
    );
}

#[tokio::test]
async fn a_close_that_is_not_official_is_saved_as_that() {
    let folder = Folder::new("unofficial");
    let (now, last) = ("2026-03-06T22:00:00Z", "2026-03-06");
    let bars = [
        us(last),
        series("SOON", last, dec!(1), 1000),
        series("^IXIC", last, dec!(0.3), 1000),
    ]
    .concat();
    let lists = [list(&["FAST", "SOON"])];
    let official = |found: &[Screened]| -> Vec<(String, Option<bool>, bool)> {
        let rows = found[0].screen.rows.iter();
        let said = "is not official yet";
        rows.map(|r| {
            (
                r.symbol.symbol().to_string(),
                r.official_close,
                r.why.contains(said),
            )
        })
        .collect()
    };
    let own = spec("hold_if = ['close > 1']");
    let found = screened(&folder, bars.clone(), now, &own, &lists, None)
        .await
        .unwrap();
    assert_eq!(found[0].screen.day.to_string(), last);
    let row = |symbol: &str, official, said| (symbol.to_string(), Some(official), said);
    assert_eq!(
        official(&found),
        [row("FAST", true, false), row("SOON", false, true)]
    );

    // One that the rule only looks at decides about every symbol.
    // These days are long ago, so a second look at the same prices would ask for nothing.
    let fresh = Folder::new("unofficial-other");
    let other = spec("hold_if = ['return(20) > return(20) of ^IXIC']");
    let found = screened(&fresh, bars, now, &other, &lists, None)
        .await
        .unwrap();
    assert_eq!(
        official(&found),
        [row("FAST", false, true), row("SOON", false, true)]
    );
    assert!(
        found[0].screen.rows[0]
            .why
            .ends_with("the last close of ^IXIC is not official yet")
    );
}

#[tokio::test]
async fn holdings_are_shown_and_never_saved() {
    let folder = Folder::new("holdings");
    let lists = [List {
        name: super::HOLDINGS.into(),
        kind: None,
        ..list(&US)
    }];
    let rule = spec("hold_if = ['close > sma(50)']");
    let found = screened(
        &folder,
        us("2026-03-06"),
        "2026-03-06T22:00:00Z",
        &rule,
        &lists,
        None,
    )
    .await
    .unwrap();
    let text = output::human(&found, &rule, false);
    assert!(text.contains("3 of 4 holdings meet your rule."), "{text}");
    assert!(
        text.contains("MEETS") && text.contains("Not saved: holdings are never saved."),
        "{text}"
    );
    assert!(
        !text.contains("PLACE") && !text.contains("The list is from today"),
        "{text}"
    );
    assert_eq!(output::json(&found)["screens"][0]["list_kind"], "holdings");

    // A rank-only basket stays whole so `--holdings` does not reject it as empty.
    let mut rank_only = spec("top = 2\nkeep = 3\nrank_by = 'return(20)'");
    for_holdings(&mut rank_only);
    check(&rank_only, &lists).unwrap();
    assert_eq!(rank_only.top, Some(2));
    assert_eq!(rank_only.rank_by.as_deref(), Some("return(20)"));
    let ranked = screened(
        &folder,
        us("2026-03-06"),
        "2026-03-06T22:00:00Z",
        &rank_only,
        &lists,
        None,
    )
    .await
    .unwrap();
    assert!(ranked[0].screen.rows.iter().any(|r| r.status.is_held()));

    // With conditions of its own, ranking is cleared so each holding is judged alone.
    let mut conditioned = spec(RULE);
    for_holdings(&mut conditioned);
    assert_eq!(
        (
            conditioned.top,
            conditioned.keep,
            conditioned.rank_by.as_deref()
        ),
        (None, None, None)
    );
    check(&conditioned, &lists).unwrap();
}

#[tokio::test]
async fn the_table_says_what_is_not_shown_and_the_json_has_all() {
    let folder = Folder::new("table");
    let symbols: Vec<String> = (0..30u8)
        .map(|n| {
            format!(
                "Q{}{}",
                char::from(b'A' + n / 10),
                char::from(b'A' + n % 10)
            )
        })
        .collect();
    let bars = (0..30).flat_map(|n| {
        series(
            &symbols[n as usize],
            "2026-03-06",
            Decimal::new(n - 9, 2),
            1000,
        )
    });
    let bars: Vec<Bar> = bars.chain(us("2026-03-06")).collect();
    let names: Vec<&str> = symbols.iter().map(String::as_str).collect();
    let rule = spec(RULE);
    let found = screened(
        &folder,
        bars,
        "2026-03-06T22:00:00Z",
        &rule,
        &[list(&names)],
        None,
    )
    .await
    .unwrap();
    let text = output::human(&found, &rule, false);
    assert!(
        text.starts_with(
            "growth on my-list.txt, USD, after 6 Mar 2026\n2 of 30 symbols chosen, 20 passed.\n"
        ),
        "{text}"
    );
    assert!(
        text.contains("Not shown: 10 out, 18 without room, 0 without an answer."),
        "{text}"
    );
    assert!(
        text.contains("Days to sell: for a position of 50000 USD, at 10% of the usual volume."),
        "{text}"
    );
    assert!(
        text.contains("Output of a rule you chose. Not advice."),
        "{text}"
    );
    let whole = output::human(&found, &rule, true);
    assert!(whole.contains("does not hold"));
    // Next to the two that are chosen, and not next to the others.
    assert_eq!(whole.matches("; extension: ").count(), 2, "{whole}");
    assert!(whole.contains(" ATR above 50-day"), "{whole}");
    let json = output::json(&found);
    assert_eq!(json["screens"][0]["rows"].as_array().unwrap().len(), 30);
    let keys: BTreeSet<&str> = json["screens"][0]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        BTreeSet::from([
            "amount",
            "currency",
            "day",
            "format",
            "keep",
            "list",
            "list_kind",
            "made_at_ns",
            "not_saved",
            "rows",
            "saved",
            "settings",
            "settings_hash",
            "since",
            "strategy",
            "top",
            "version"
        ])
    );
    let keys: BTreeSet<&str> = json["screens"][0]["rows"][0]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        BTreeSet::from([
            "change",
            "close",
            "day",
            "days_to_sell",
            "extension_atr",
            "kind",
            "official_close",
            "place",
            "rank",
            "source",
            "status",
            "symbol",
            "why"
        ])
    );
    assert_eq!(json["screens"][0]["format"], json!(1));
    let csv = output::csv(found.iter().map(|one| &one.screen), |_| true);
    assert_eq!(csv.lines().count(), 31);
    assert!(
        csv.starts_with("day,list,currency,strategy,symbol,kind,status,"),
        "{csv}"
    );
}

#[tokio::test]
async fn the_chosen_symbols_are_written_with_their_day() {
    let folder = Folder::new("out");
    let now = "2026-03-06T22:00:00Z";
    let found = screened(
        &folder,
        us("2026-03-06"),
        now,
        &spec(RULE),
        &[list(&US)],
        None,
    )
    .await
    .unwrap();
    let path = folder.0.join("chosen.txt");
    may_write(&path).unwrap();
    write_list(&path, &found).unwrap();
    // It may be replaced, and a file of the user may not.
    may_write(&path).unwrap();
    let own = folder.write("own.txt", "AAPL\n");
    assert!(
        may_write(&own)
            .unwrap_err()
            .to_string()
            .contains("left alone")
    );

    // Also when it came while the prices were loading.
    assert!(
        write_list(&own, &found)
            .unwrap_err()
            .to_string()
            .contains("left alone")
    );
    assert_eq!(std::fs::read_to_string(&own).unwrap(), "AAPL\n");
    let longer = format!("{}\n# more\n", std::fs::read_to_string(&path).unwrap());
    std::fs::write(&path, longer).unwrap();
    write_list(&path, &found).unwrap();
    assert!(!std::fs::read_to_string(&path).unwrap().contains("# more"));

    let file = SymbolFile::read(&path).unwrap();
    let ids: Vec<String> = file.ids().iter().map(ToString::to_string).collect();
    assert_eq!(ids, ["AUTO:FAST", "AUTO:MID"]);
    let warned = |day: &str| file.chosen_later(day.parse().unwrap());
    assert!(warned("2026-03-05").unwrap().contains("on 2026-03-06"));
    assert_eq!(warned("2026-03-06"), None);
    assert_eq!(
        SymbolFile::read(&own)
            .unwrap()
            .chosen_later("2020-01-01".parse().unwrap()),
        None
    );

    let none = spec("hold_if = ['close > 2 * sma(50)']");
    let found = screened(&folder, us("2026-03-06"), now, &none, &[list(&US)], None)
        .await
        .unwrap();
    assert!(
        write_list(&path, &found)
            .unwrap_err()
            .to_string()
            .contains("no symbol was chosen")
    );
}

fn args(line: &[&str]) -> Result<CheckArgs, clap::Error> {
    let line = ["stockwise", "screen", "check", "rule.toml"]
        .iter()
        .chain(line);
    match Cli::try_parse_from(line)?.command {
        Some(Command::Screen {
            action: ScreenCommand::Check(args),
        }) => Ok(args),
        other => panic!("{other:?}"),
    }
}

#[test]
fn several_lists_are_read_and_each_keeps_its_name() {
    let folder = Folder::new("lists");
    let a = folder.write("a.txt", "AAPL\nMSFT\n");
    let b = folder.write("b.txt", "AAPL, KO\n");
    let (a, b) = (a.to_str().unwrap(), b.to_str().unwrap());
    let cfg = "[[groups]]\nname = \"india\"\nwatch = [\"INFY.NS\"]\n";
    let cfg = WorkspaceConfig::load_from_str(cfg).unwrap();
    let args = |line: &[&str]| args(line).unwrap();
    let asked = args(&[
        "--file",
        a,
        "--file",
        b,
        "--group",
        "india",
        "--symbols",
        "AAPL",
    ]);
    let found = lists(&cfg, (&asked.file, &asked.group, false), &asked.symbols).unwrap();
    let names: Vec<(&str, usize)> = found
        .iter()
        .map(|l| (l.name.as_str(), l.ids.len()))
        .collect();
    assert_eq!(
        names,
        [("a.txt", 2), ("b.txt", 2), ("india", 1), ("AAPL", 1)]
    );
    check(&spec(RULE), &found).unwrap();
    let twice = args(&["--file", a, "--file", a]);
    let twice = lists(&cfg, (&twice.file, &[], false), &[]).unwrap();
    let said = check(&spec(RULE), &twice).unwrap_err().to_string();
    assert!(said.contains("two lists are called `a.txt`"), "{said}");
}

#[test]
fn the_command_line_is_checked() {
    for wrong in [
        &[][..],
        &["--holdings", "--symbols", "AAPL"],
        &["--holdings", "--out", "x.txt"],
    ] {
        assert!(args(wrong).is_err(), "{wrong:?}");
    }
    args(&["--holdings"]).unwrap();
    assert_eq!(log_path().file_name().unwrap(), "screens.db");
    let long: Vec<String> = (0..501).map(|n| format!("S{n}")).collect();
    let long: Vec<&str> = long.iter().map(String::as_str).collect();
    let said = check(&spec(RULE), &[list(&long)]).unwrap_err().to_string();
    assert!(said.contains("at most 500"), "{said}");
    assert_eq!(day_of(at("2026-03-06T00:00:00Z")), "2026-03-06");
}

/// Twenty symbols from `QAA` on. The further on, the faster it rises.
fn twenty(last: &str) -> (Vec<String>, Vec<Bar>) {
    let names: Vec<String> = (0..20)
        .map(|n| format!("QA{}", char::from(b'A' + n)))
        .collect();
    let bars = (1..)
        .zip(&names)
        .flat_map(|(n, name)| series(name, last, Decimal::new(n, 2), 1000));
    let bars = bars.chain(series("^GSPC", last, dec!(0.1), 1000)).collect();
    (names, bars)
}

async fn scored(folder: &Folder, now: &str, saved: &[SavedScreen], from: &str) -> score::Scored {
    let (names, bars) = twenty("2026-12-30");
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let (now_ns, feed) = (at(now), Feed(bars, Vec::new()));
    let (vault, own) = (
        Vault::open(&folder.0.join("vault")).unwrap(),
        Own::default(),
    );
    let ground = score::Ground {
        feed: &feed,
        vault: &vault,
        sources: Sources {
            feed: &feed,
            edgar: None,
            own: &own,
            cache: None,
            now_ns,
        },
        charges: PriceList::default(),
        saved,
        from_ns: at(from),
    };
    score::score(spec(RULE), &list(&names), &ground)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_past_and_the_saved_screens_are_scored_apart() {
    let folder = Folder::new("score");
    let (names, bars) = twenty("2026-12-30");
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let (log, lists) = (folder.log(), [list(&names)]);
    for day in ["2026-10-05", "2026-11-02", "2026-12-01"] {
        let bars = bars
            .iter()
            .filter(|b| day_of(b.open_ts_ns).as_str() <= day)
            .cloned()
            .collect();
        let now = format!("{day}T22:00:00Z");
        screened(&folder, bars, &now, &spec(RULE), &lists, Some(&log))
            .await
            .unwrap();
    }
    let saved = ScreenLog::open_existing(&log)
        .unwrap()
        .unwrap()
        .screens()
        .unwrap();
    assert_eq!(saved.len(), 3);
    let now = "2026-12-30T22:00:00Z";
    let found = scored(&folder, now, &saved, "2025-10-01T00:00:00Z").await;
    // October 2025 to November 2026; December is not over.
    assert_eq!(found.past.found.periods, 14);
    let best: Vec<f64> = found
        .past
        .found
        .groups
        .iter()
        .map(|group| group.average_pct)
        .collect();
    assert!(best[0] > best[1] && best[1] > best[2], "{best:?}");
    let own = found.saved.as_ref().unwrap();
    assert_eq!((own.found.periods, own.found.tries), (2, 1));
    let text = score::human(&found);
    assert!(
        text.contains("The past, tested again, 1 Oct 2025 to 1 Dec 2026"),
        "{text}"
    );
    assert!(
        text.contains("Too few to judge: 14 months finished so far"),
        "{text}"
    );
    assert!(
        text.contains("Your saved screens, 5 Oct 2026 to 1 Dec 2026"),
        "{text}"
    );
    assert!(
        text.contains("The list is from today. Shares that failed before are missing"),
        "{text}"
    );
    assert!(
        !text.to_lowercase().contains("alpha") && !text.contains("predict"),
        "{text}"
    );
    let json = score::json(&found);
    assert_eq!(json["past"]["verdict"], "too_few");
    assert_eq!(json["past"]["groups"][0]["group"], "best");
    assert_eq!(json["saved"]["periods"], 2);
    // Three groups and the list, twice, and the head.
    assert_eq!(score::csv(&found).lines().count(), 9);

    // A later start of the past changes nothing in the other record.
    let later = scored(&folder, now, &saved, "2026-11-10T00:00:00Z").await;
    assert_eq!(later.saved.as_ref().unwrap().found, own.found);
    assert!(later.past.found.periods < 2);

    // Another rule on the same list is one more try, for both.
    let mut more = saved.clone();
    more.push(SavedScreen {
        settings_hash: "other".into(),
        ..saved[0].clone()
    });
    let found = scored(&folder, now, &more, "2025-10-01T00:00:00Z").await;
    assert_eq!(found.saved.unwrap().found.tries, 2);

    let found = scored(&folder, now, &[], "2025-10-01T00:00:00Z").await;
    assert!(found.saved.is_none());
    assert!(score::human(&found).contains("Your saved screens: none yet"));
}

#[tokio::test]
async fn prices_that_are_late_for_a_whole_market_choose_nothing() {
    let folder = Folder::new("late-market");
    let names = ["AAA.NS", "BBB.NS", "CCC.NS"];
    let (log, lists) = (folder.log(), [list(&names)]);
    let india = |last: &str| -> Vec<Bar> {
        let all = names.iter().chain(&["^NSEI"]);
        all.flat_map(|name| series(name, last, dec!(1), 1000))
            .collect()
    };
    let (friday, rule) = ("2026-03-06T22:00:00Z", spec(RULE));
    // The index has no newer price either, so the loader sees nothing wrong.
    let bars = india("2026-03-05");
    let late = screened(&folder, bars, friday, &rule, &lists, Some(&log));
    let late = late.await.unwrap();
    for row in &late[0].screen.rows {
        assert_eq!((row.status, row.close), (Status::NoAnswer, None));
        assert_eq!(row.why, "no price for 6 Mar 2026");
    }
    // The real screen of the day can still be saved.
    assert_eq!(late[0].saved, Err("there are no prices"));
    let (bars, later) = (india("2026-03-06"), Folder::new("late-market-2"));
    let found = screened(&later, bars, friday, &rule, &lists, Some(&log));
    let found = found.await.unwrap();
    assert_eq!(found[0].saved, Ok(KeptAs::New));
    assert_eq!(results(&found[0])[0].1, Status::Chosen);
}

#[tokio::test]
async fn a_currency_that_only_the_prices_name_needs_an_amount_too() {
    let folder = Folder::new("pence");
    let pence = QuoteUnit::from_feed("GBp").unwrap();
    let mut bars = series("VOD.L", "2026-03-06", dec!(1), 1000);
    for bar in &mut bars {
        // London opens at 8:00 for 8.5 hours.
        bar.open_ts_ns -= DAY_NS * 13 / 48;
        bar.close_ts_ns = bar.open_ts_ns + DAY_NS * 17 / 48;
        bar.instrument = bar.instrument.clone().with_unit(pence);
    }
    let rule = spec("min_turnover = { USD = '5' }");
    let now = "2026-03-06T22:00:00Z";
    let refused = screened(&folder, bars, now, &rule, &[list(&["VOD.L"])], None).await;
    let refused = match refused {
        Ok(found) => panic!("{:#?}", found[0].screen.rows),
        Err(why) => why.to_string(),
    };
    assert!(refused.contains("no amount for GBP"), "{refused}");
}

#[tokio::test]
async fn the_saved_amount_is_the_one_that_was_counted_with() {
    let folder = Folder::new("amount");
    let three = spec("top = 3\nrank_by = 'return(20)'");
    let (bars, now) = (us("2026-03-06"), "2026-03-06T22:00:00Z");
    let found = screened(&folder, bars.clone(), now, &three, &[list(&US)], None).await;
    let screen = &found.unwrap()[0].screen;
    let amount = screen.amount.unwrap();
    assert_eq!(amount, dec!(33333.33));
    let row = &screen.rows[0];
    let own: Vec<Bar> = (bars.into_iter())
        .filter(|bar| bar.instrument == row.symbol)
        .collect();
    let usual = usual_turnover(&own).unwrap();
    assert_eq!(row.days_to_sell, days_to_sell(amount, usual));
}

#[test]
fn a_file_takes_one_list_in_one_currency() {
    assert_eq!(tables(&[list(&US)]), 1);
    assert_eq!(tables(&[list(&["AAPL", "INFY.NS"])]), 2);
    assert_eq!(tables(&[list(&US), list(&["KO"])]), 2);
    one_table(1).unwrap();
    assert!(
        one_table(2)
            .unwrap_err()
            .to_string()
            .contains("this command has 2")
    );
}

#[tokio::test]
async fn a_screen_without_any_answer_is_not_saved() {
    let folder = Folder::new("no-answer");
    let (log, lists) = (folder.log(), [list(&US)]);
    let now = "2026-03-06T22:00:00Z";
    // Nobody can know it: there are prices, and no contact for the SEC.
    let rule = spec("hold_if = ['roe > 0.1']");
    let found = screened(&folder, us("2026-03-06"), now, &rule, &lists, Some(&log));
    let found = found.await.unwrap();
    let rows = &found[0].screen.rows;
    assert!(
        rows.iter()
            .all(|row| row.status == Status::NoAnswer && row.close.is_some())
    );
    assert_eq!(found[0].saved, Err("no symbol has an answer"));
}
