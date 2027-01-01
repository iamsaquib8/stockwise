//! Made-up accounts and prices around Christmas 2026, and a clock that stands where each test puts it.

use super::*;
use crate::cli::config::WorkspaceConfig;
use crate::cli::run_days::Days;
use crate::cli::run_log::{Line, Seen, Settings};
use crate::cli::runtime::parse_ids;
use async_trait::async_trait;
use chrono::Datelike;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use stockwise_engine::CostModel;
use stockwise_types::{
    Currency, ExecutionEvent, Money, OrderIntent, OrderType, Price, Tick, TimeInForce,
};

fn at(rfc3339: &str) -> i64 {
    let time = DateTime::parse_from_rfc3339(rfc3339).unwrap();
    time.timestamp_nanos_opt().unwrap()
}

fn day(text: &str) -> NaiveDate {
    text.parse().unwrap()
}

fn aapl() -> InstrumentId {
    "AAPL".parse().unwrap()
}

/// Open and close of a share on a day.
fn hours_of(symbol: &str, on: &str) -> (i64, i64) {
    let id: InstrumentId = symbol.parse().unwrap();
    let hours = hours::session_ns(&id, i64::from(day(on).to_epoch_days())).unwrap();
    (hours.start, hours.end)
}

/// A market with every weekday but the holidays.
struct Feed {
    now_ns: i64,
    holidays: Vec<&'static str>,
    /// Days that are listed with the price of the day before and without volume.
    idle: Vec<&'static str>,
    /// A day whose closing price has not come yet.
    late: Option<&'static str>,
    down: bool,
    no_quotes: bool,
    asked: AtomicUsize,
}

impl Feed {
    fn at(now: &str) -> Self {
        Self {
            now_ns: at(now),
            holidays: vec!["2026-12-25", "2027-01-01"],
            idle: Vec::new(),
            late: None,
            down: false,
            no_quotes: false,
            asked: AtomicUsize::new(0),
        }
    }

    /// The days with trading that have begun, with their open and close.
    fn traded(&self, id: &InstrumentId) -> Vec<(NaiveDate, i64, i64)> {
        let days = day("2026-10-01").iter_days().take(120);
        let days = days.filter(|d| self.holidays.iter().all(|h| day(h) != *d));
        let days = days.filter(|d| self.idle.iter().all(|h| day(h) != *d));
        let days = days.filter(|d| d.weekday().number_from_monday() < 6);
        let days = days.map(|d| {
            let (open, close) = hours_of(id.symbol(), &d.to_string());
            (d, open, close)
        });
        days.filter(|(_, open, _)| *open <= self.now_ns).collect()
    }
}

#[async_trait]
impl MarketFeed for Feed {
    fn id(&self) -> &str {
        "made-up"
    }

    async fn fetch_quote(&self, id: &InstrumentId) -> Result<Tick, VenueError> {
        if self.down || self.no_quotes {
            return Err(VenueError::Disconnected("no connection".into()));
        }
        let (_, _, close) = *self.traded(id).last().unwrap();
        Ok(Tick {
            instrument: id.clone(),
            ts_ns: close.min(self.now_ns),
            last: Price::try_new(dec!(100)).unwrap(),
            size: Qty::new(dec!(1)),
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
        unreachable!("the status asks for a range")
    }

    async fn fetch_bars_between(
        &self,
        id: &InstrumentId,
        resolution: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<Vec<Bar>, VenueError> {
        assert_eq!((resolution, to_ns), ("1d", self.now_ns));
        self.asked.fetch_add(1, Ordering::Relaxed);
        if self.down {
            return Err(VenueError::Disconnected("no connection".into()));
        }
        let bar = |open_ts_ns, close_ts_ns, price: i64, volume| {
            let price = Price::try_new(price.into()).unwrap();
            Bar {
                instrument: id.clone(),
                open_ts_ns,
                close_ts_ns,
                open: price,
                high: price,
                low: price,
                close: price,
                volume,
            }
        };
        let mut bars: Vec<Bar> = (100..)
            .zip(self.traded(id))
            .filter(|(_, (d, ..))| self.late.is_none_or(|late| day(late) != *d))
            .map(|(n, (_, open, close))| bar(open, close, n, dec!(1000)))
            // As Yahoo's feed: in India only once the close is final.
            .filter(|b| hours::is_final_day(b, self.now_ns))
            .collect();
        for idle in &self.idle {
            let (open, close) = hours_of(id.symbol(), idle);
            let before = bars.iter().rposition(|b| b.open_ts_ns < open).unwrap();
            let price = bars[before].close;
            let mut listed = bar(open, close, 1, dec!(0));
            (listed.open, listed.high, listed.low, listed.close) = (price, price, price, price);
            bars.insert(before + 1, listed);
        }
        bars.retain(|b| b.open_ts_ns >= from_ns);
        Ok(bars)
    }
}

/// A folder with a paper account and the files beside it.
struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// One start of `run`: the days it traded, and those that it came too late for.
struct Start<'a> {
    name: &'a str,
    symbols: &'a [&'a str],
    resolution: &'a str,
    once: bool,
    at: &'a str,
    traded: &'a [&'a str],
    late: &'a [&'a str],
    /// `None` for one that is on or ended without a word, last seen at `seen`.
    stopped: Option<&'a str>,
    seen: Option<&'a str>,
    more: Vec<Line>,
}

impl Default for Start<'_> {
    fn default() -> Self {
        Self {
            name: "sma-cross",
            symbols: &["AAPL"],
            resolution: "1d",
            once: true,
            at: "",
            traded: &[],
            late: &[],
            stopped: None,
            seen: None,
            more: Vec::new(),
        }
    }
}

impl Home {
    fn new(tag: &str) -> Self {
        let name = format!("stockwise-status-{tag}-{}", std::process::id());
        let home = Self(std::env::temp_dir().join(name));
        let _ = std::fs::remove_dir_all(&home.0);
        std::fs::create_dir_all(&home.0).unwrap();
        home
    }

    /// With an account in which nothing was traded.
    fn with_account(tag: &str) -> Self {
        let home = Self::new(tag);
        let mut paper = PaperBackplane::open(&home.account()).unwrap();
        paper
            .deposit(Money::new(dec!(100000), Currency::USD))
            .unwrap();
        home
    }

    fn account(&self) -> PathBuf {
        self.0.join("paper.db")
    }

    /// Write what a start of `run` leaves behind.
    fn start(&self, start: Start<'_>) {
        let ids: Vec<String> = start.symbols.iter().map(ToString::to_string).collect();
        let ids = parse_ids(&ids).unwrap();
        let spec = resolve_strategy_spec(start.name, Qty::new(DEFAULT_ORDER_QTY)).unwrap();
        let spec = spec.with_symbols(&ids);
        let risk = WorkspaceConfig::default().risk;
        let started_ns = at(start.at);
        let mut settings = Settings::of(
            started_ns,
            start.name,
            None,
            None,
            &spec,
            start.resolution,
            risk,
        );
        settings.once = start.once;
        let mut lines = vec![Line::Start(Box::new(settings))];
        for (days, traded) in [(start.late, false), (start.traded, true)] {
            for (on, id) in days.iter().flat_map(|d| ids.iter().map(move |id| (d, id))) {
                let (open_ns, close_ns) = hours_of(id.symbol(), on);
                lines.push(Line::Bar(Seen {
                    symbol: id.to_string(),
                    open_ns,
                    close_ns,
                    traded,
                    orders: Vec::new(),
                }));
            }
        }
        lines.extend(start.more);
        lines.extend(start.seen.map(|seen| Line::On { at_ns: at(seen) }));
        let stopped = start.stopped.map(at);
        // `--once` ends a minute after it began.
        let stopped = stopped.or(start.once.then_some(started_ns + MINUTE_NS));
        lines.extend(stopped.map(|at_ns| Line::Stop { at_ns }));
        let dir = run_log::dir_beside(&self.account());
        std::fs::create_dir_all(&dir).unwrap();
        let lines: Vec<String> = lines
            .iter()
            .map(|l| serde_json::to_string(l).unwrap())
            .collect();
        std::fs::write(dir.join(format!("{started_ns}-1.jsonl")), lines.join("\n")).unwrap();

        // What it notes for the next start.
        let newest = start.traded.iter().chain(start.late).max();
        let Some(newest) = newest else { return };
        let dir = run_days::dir_beside(&self.account());
        let days = Days::claim(&dir, start.name, &ids).unwrap().unwrap();
        days.change(|saved| {
            for id in &ids {
                let share = saved.shares.entry(run_days::key(id)).or_default();
                share.decided(hours_of(id.symbol(), newest).0, None);
                if start.once {
                    share
                        .missed
                        .extend(start.late.iter().map(ToString::to_string));
                }
            }
        })
        .unwrap();
    }

    /// `run --once` in the evening of each of `days`.
    fn evenings(&self, name: &str, symbols: &[&str], days: &[&str]) {
        for on in days {
            self.start(Start {
                name,
                symbols,
                at: &format!("{on}T22:00:00Z"),
                traded: &[on],
                ..Start::default()
            });
        }
    }

    fn order(&self, id: &str, symbol: &str, side: Side, placed: &str) {
        let instrument: InstrumentId = symbol.parse().unwrap();
        let intent = OrderIntent::Submit {
            client_order_id: id.into(),
            instrument: instrument.clone(),
            side,
            qty: Qty::new(dec!(3)),
            order_type: OrderType::Market,
            tif: TimeInForce::Day,
        };
        let mut paper = PaperBackplane::open(&self.account()).unwrap();
        let event = paper.submit_for_next_price(
            &intent,
            Price::try_new(dec!(100)).unwrap(),
            Currency::USD,
            &CostModel::for_instrument(&instrument),
            &WorkspaceConfig::default().risk,
            &BTreeMap::new(),
            at(placed),
        );
        assert!(
            matches!(event, Ok(ExecutionEvent::Accepted { .. })),
            "{event:?}"
        );
    }

    async fn ask(&self, feed: &Feed, typed: Option<&str>) -> Result<(Value, String)> {
        let status = status(
            feed,
            &self.account(),
            typed,
            feed.now_ns,
            &ExtraDays::default(),
        )
        .await?;
        let text = human(&status, feed.now_ns);
        Ok((serde_json::to_value(&status)?, text))
    }

    async fn see(&self, feed: &Feed) -> (Value, String) {
        self.ask(feed, None).await.unwrap()
    }

    /// Path, time of change and text of every file.
    fn files(&self) -> BTreeMap<PathBuf, (std::time::SystemTime, Vec<u8>)> {
        let mut folders = vec![self.0.clone()];
        let mut files = BTreeMap::new();
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                } else {
                    let changed = path.metadata().unwrap().modified().unwrap();
                    files.insert(path.clone(), (changed, std::fs::read(path).unwrap()));
                }
            }
        }
        files
    }
}

const WEEK: [&str; 3] = ["2026-12-22", "2026-12-23", "2026-12-24"];

#[tokio::test]
async fn a_strategy_that_decided_on_the_newest_day_is_up_to_date() {
    let home = Home::with_account("current");
    home.evenings("sma-cross", &["AAPL", "MSFT"], &WEEK);
    let (json, text) = home.see(&Feed::at("2026-12-24T23:00:00Z")).await;
    assert_eq!(json["behind"], false, "{json:#}");
    let s = &json["strategies"][0];
    assert_eq!(json["strategies"].as_array().unwrap().len(), 1);
    assert_eq!(s["symbols"], json!(["AUTO:AAPL", "AUTO:MSFT"]));
    assert_eq!((&s["mode"], &s["on_now"]), (&json!("once"), &json!(false)));
    assert_eq!(s["last_started_at"], "2026-12-24T22:00:00Z");
    assert_eq!(s["last_seen_at"], "2026-12-24T22:01:00Z");
    assert_eq!(s["last_decided_day"], "2026-12-24");
    assert_eq!(s["missed_days"], json!([]));
    assert_eq!(s["start_before"], Value::Null);
    assert!(text.contains("sma-cross (1d): up to date"), "{text}");
    assert!(text.contains("AAPL, MSFT"), "{text}");
    assert!(
        text.contains("with --once, last on 2026-12-24 22:00 UTC"),
        "{text}"
    );
}

/// Friday is Christmas, so Thursday stays the newest day until Monday's close.
#[tokio::test]
async fn a_holiday_and_a_weekend_are_no_missed_days() {
    let home = Home::with_account("holiday");
    home.evenings("sma-cross", &["AAPL"], &WEEK);
    for now in [
        "2026-12-25T18:00:00Z",
        "2026-12-25T23:00:00Z",
        "2026-12-27T12:00:00Z",
        "2026-12-28T16:00:00Z",
    ] {
        let (json, text) = home.see(&Feed::at(now)).await;
        assert_eq!(json["behind"], false, "{now}: {json:#}");
        assert_eq!(json["strategies"][0]["missed_days"], json!([]), "{text}");
    }
}

#[tokio::test]
async fn an_indian_holiday_that_yahoo_lists_is_none_either() {
    let home = Home::with_account("idle");
    home.evenings("sma-cross", &["INFY.NS"], &WEEK);
    let mut feed = Feed::at("2026-12-25T14:00:00Z");
    (feed.holidays, feed.idle) = (Vec::new(), vec!["2026-12-25"]);
    let (json, _) = home.see(&feed).await;
    assert_eq!(json["behind"], false, "{json:#}");
    // The same day with trading.
    feed.idle.clear();
    let (json, _) = home.see(&feed).await;
    assert_eq!(json["behind"], true, "{json:#}");
}

#[tokio::test]
async fn a_finished_day_without_a_start_is_behind_and_says_until_when_it_can_be_made_up() {
    let home = Home::with_account("behind");
    home.evenings("sma-cross", &["AAPL"], &WEEK);
    let (json, text) = home.see(&Feed::at("2026-12-28T22:00:00Z")).await;
    let s = &json["strategies"][0];
    assert_eq!(
        (&json["behind"], &s["behind"]),
        (&json!(true), &json!(true))
    );
    assert_eq!(s["last_decided_day"], "2026-12-24");
    assert_eq!(s["shares"][0]["newest_finished_day"], "2026-12-28");
    assert_eq!(s["start_before"], "2026-12-29T14:30:00Z");
    assert_eq!(s["missed_days"], json!([]));
    assert!(text.contains("sma-cross (1d): BEHIND"), "{text}");
    assert!(
        text.contains("2026-12-28 is over and not decided on. `run --once` still can until 2026-12-29 14:30 UTC"),
        "{text}"
    );

    // Nobody started it again.
    let (json, text) = home.see(&Feed::at("2027-01-04T12:00:00Z")).await;
    let s = &json["strategies"][0];
    let gone = ["2026-12-28", "2026-12-29", "2026-12-30"];
    assert_eq!(s["missed_days"], json!(gone), "{text}");
    assert_eq!(s["shares"][0]["newest_finished_day"], "2026-12-31");
    // Friday 2027-01-01 is a known NYSE holiday (New Year's Day), so `start_before` points to Monday's open.
    assert_eq!(
        (&s["behind"], &s["start_before"]),
        (&json!(true), &json!("2027-01-04T14:30:00Z"))
    );
}

#[tokio::test]
async fn days_that_a_start_came_too_late_for_are_missed() {
    let home = Home::with_account("late");
    home.evenings("sma-cross", &["AAPL"], &["2026-12-21"]);
    home.start(Start {
        at: "2026-12-23T22:00:00Z",
        late: &["2026-12-22"],
        traded: &["2026-12-23"],
        ..Start::default()
    });
    let (json, text) = home.see(&Feed::at("2026-12-23T23:00:00Z")).await;
    assert_eq!(json["behind"], false, "{json:#}");
    assert_eq!(json["strategies"][0]["missed_days"], json!(["2026-12-22"]));
    assert!(text.contains("missed       2026-12-22"), "{text}");

    // A timer that always comes after the open trades nothing, and that is not up to date.
    home.start(Start {
        at: "2026-12-28T15:00:00Z",
        late: &["2026-12-24"],
        ..Start::default()
    });
    let (json, _) = home.see(&Feed::at("2026-12-28T16:00:00Z")).await;
    let s = &json["strategies"][0];
    assert_eq!(s["last_decided_day"], "2026-12-23", "{json:#}");
    assert_eq!(
        (&s["behind"], &s["start_before"]),
        (&json!(true), &Value::Null)
    );
    assert_eq!(s["missed_days"], json!(["2026-12-22", "2026-12-24"]));
}

#[tokio::test]
async fn without_a_connection_it_is_not_known() {
    let home = Home::with_account("down");
    home.evenings("sma-cross", &["AAPL", "MSFT"], &WEEK);
    let mut feed = Feed::at("2026-12-28T22:00:00Z");
    feed.down = true;
    let (json, text) = home.see(&feed).await;
    let s = &json["strategies"][0];
    assert_eq!(
        (&json["behind"], &s["behind"]),
        (&Value::Null, &Value::Null)
    );
    let why = s["why_not_known"].as_str().unwrap();
    assert!(why.contains("no connection"), "{why}");
    assert_eq!(s["last_decided_day"], "2026-12-24");
    assert!(text.contains("not known whether it is behind"), "{text}");
    // It does not wait for the same failure again for each share.
    assert_eq!(feed.asked.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn a_closing_price_that_has_not_come_is_not_taken_for_a_holiday() {
    let home = Home::with_account("no-close");
    home.evenings("sma-cross", &["AAPL"], &WEEK);
    let mut feed = Feed::at("2026-12-28T21:10:00Z");
    feed.late = Some("2026-12-28");
    // The last quote is of that day, so its market was open.
    let (json, _) = home.see(&feed).await;
    assert_eq!(json["behind"], true, "{json:#}");
    feed.no_quotes = true;
    let (json, _) = home.see(&feed).await;
    assert_eq!(json["behind"], Value::Null, "{json:#}");
    let why = json["strategies"][0]["why_not_known"].as_str().unwrap();
    assert!(why.contains("no closing price for 2026-12-28"), "{why}");
}

#[tokio::test]
async fn a_run_that_stays_on_says_whether_it_is_on() {
    let on = |stopped, seen| Start {
        once: false,
        at: "2026-12-21T15:00:00Z",
        traded: &["2026-12-21", "2026-12-22"],
        stopped,
        seen,
        ..Start::default()
    };
    let home = Home::with_account("on");
    home.start(on(None, Some("2026-12-22T22:55:00Z")));
    let (json, text) = home.see(&Feed::at("2026-12-22T23:00:00Z")).await;
    let s = &json["strategies"][0];
    assert_eq!(
        (&s["mode"], &s["on_now"]),
        (&json!("stays_on"), &json!(true))
    );
    assert_eq!(
        (&s["behind"], &s["missed_days"]),
        (&json!(false), &json!([]))
    );
    assert!(text.contains("and it is on"), "{text}");
    // The computer went off that night. A new start does not trade the days before it.
    let (json, text) = home.see(&Feed::at("2026-12-24T22:00:00Z")).await;
    let s = &json["strategies"][0];
    assert_eq!((&s["behind"], &s["on_now"]), (&json!(true), &json!(false)));
    assert_eq!(s["missed_days"], json!(["2026-12-23", "2026-12-24"]));
    assert_eq!(s["start_before"], Value::Null);
    assert!(
        text.contains("ended without a word after 2026-12-22"),
        "{text}"
    );

    home.start(on(Some("2026-12-22T23:00:00Z"), None));
    let (_, text) = home.see(&Feed::at("2026-12-24T22:00:00Z")).await;
    assert!(text.contains("stopped on 2026-12-22 23:00 UTC"), "{text}");

    // It is on again since Monday noon. Only the calendar knows that Wednesday and Thursday are missing.
    home.start(Start {
        once: false,
        at: "2026-12-28T17:00:00Z",
        traded: &["2026-12-28"],
        seen: Some("2026-12-28T22:00:00Z"),
        ..Start::default()
    });
    let (json, _) = home.see(&Feed::at("2026-12-28T22:05:00Z")).await;
    let s = &json["strategies"][0];
    assert_eq!(s["behind"], false, "{json:#}");
    assert_eq!(s["missed_days"], json!(["2026-12-23", "2026-12-24"]));
}

/// A `run` that was started in the evening has nothing to do until the next close, and `run --once` has.
#[tokio::test]
async fn the_day_before_the_first_start_counts_for_once_only() {
    for (once, behind) in [(false, false), (true, true)] {
        let home = Home::with_account(&format!("first-{once}"));
        home.start(Start {
            once,
            at: "2026-12-22T22:00:00Z",
            seen: Some("2026-12-22T22:30:00Z"),
            ..Start::default()
        });
        let (json, _) = home.see(&Feed::at("2026-12-22T22:35:00Z")).await;
        let s = &json["strategies"][0];
        assert_eq!(s["behind"], behind, "{json:#}");
        assert_eq!(s["last_decided_day"], Value::Null);
        assert_eq!(s["missed_days"], json!([]));
    }
}

#[tokio::test]
async fn each_strategy_in_one_account_has_its_own_state_and_orders() {
    let home = Home::with_account("several");
    home.evenings("sma-cross", &["AAPL", "MSFT"], &WEEK);
    home.evenings("breakout", &["AAPL"], &WEEK[..2]);
    home.order(
        "run-7-sma-cross-1",
        "MSFT",
        Side::Buy,
        "2026-12-24T22:00:00Z",
    );
    home.order(
        "run-7-breakout-stop-2",
        "AAPL",
        Side::Buy,
        "2026-12-23T22:00:00Z",
    );
    home.order("cli-8", "AAPL", Side::Buy, "2026-12-23T22:00:00Z");
    let feed = Feed::at("2026-12-24T23:00:00Z");
    let (json, text) = home.see(&feed).await;
    assert_eq!(json["behind"], true, "{json:#}");
    let of = |name: &str| {
        let all = json["strategies"].as_array().unwrap();
        all.iter().find(|s| s["strategy"] == name).unwrap()
    };
    assert_eq!(of("sma-cross")["behind"], false);
    assert_eq!(of("breakout")["behind"], true);
    let orders = |name| {
        let orders = of(name)["waiting_orders"].as_array().unwrap();
        let ids = orders.iter().map(|o| o["id"].clone());
        ids.collect::<Vec<_>>()
    };
    assert_eq!(orders("sma-cross"), ["run-7-sma-cross-1"]);
    assert_eq!(orders("breakout"), ["run-7-breakout-stop-2"]);
    assert!(text.contains("waiting      buy 3 MSFT at market"), "{text}");
    // A share that both trade is asked for once.
    assert_eq!(feed.asked.load(Ordering::Relaxed), 2);

    let (json, text) = home.ask(&feed, Some("sma-cross")).await.unwrap();
    assert_eq!(json["behind"], false);
    assert!(!text.contains("breakout"), "{text}");
    let why = home.ask(&feed, Some("rsi")).await.unwrap_err().to_string();
    assert!(
        why.contains("has not traded `rsi`") && why.contains("`breakout`, `sma-cross`"),
        "{why}"
    );
}

/// One share of a basket has no closing price, so the basket waits, also with the other one.
#[tokio::test]
async fn a_strategy_is_behind_when_one_of_its_shares_is() {
    let home = Home::with_account("one-share");
    home.evenings("sma-cross", &["AAPL", "MSFT"], &WEEK[..2]);
    home.evenings("sma-cross", &["AAPL"], &WEEK[2..]);
    // The files of the last start name both.
    let newest = run_log::dir_beside(&home.account());
    let newest = newest.join(format!("{}-1.jsonl", at("2026-12-24T22:00:00Z")));
    let text = std::fs::read_to_string(&newest).unwrap();
    let both = text.replacen("[\"AUTO:AAPL\"]", "[\"AUTO:AAPL\",\"AUTO:MSFT\"]", 1);
    assert_ne!(text, both);
    std::fs::write(&newest, both).unwrap();
    let (json, text) = home.see(&Feed::at("2026-12-24T23:00:00Z")).await;
    let s = &json["strategies"][0];
    assert_eq!(s["behind"], true, "{json:#}");
    let behind: Vec<_> = s["shares"].as_array().unwrap().iter().collect();
    assert_eq!(
        (&behind[0]["behind"], &behind[1]["behind"]),
        (&json!(false), &json!(true))
    );
    assert!(text.contains("decided on   MSFT: 2026-12-23"), "{text}");
}

#[tokio::test]
async fn a_start_with_other_symbols_hides_nothing() {
    let home = Home::with_account("symbols");
    // One more share: the same strategy goes on.
    home.evenings("sma-cross", &["AAPL"], &["2026-12-21"]);
    home.evenings("sma-cross", &["AAPL", "MSFT"], &["2026-12-22"]);
    let (json, _) = home.see(&Feed::at("2026-12-22T23:00:00Z")).await;
    assert_eq!(json["strategies"].as_array().unwrap().len(), 1);
    assert_eq!(json["behind"], false, "{json:#}");
    // One less: nobody decides on MSFT any more.
    home.evenings("sma-cross", &["AAPL"], &["2026-12-23"]);
    let (json, text) = home.see(&Feed::at("2026-12-23T23:00:00Z")).await;
    let all = json["strategies"].as_array().unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(
        (&all[0]["replaced"], &all[1]["replaced"]),
        (&json!(false), &json!(true))
    );
    assert_eq!(
        (&json["behind"], &all[1]["behind"]),
        (&json!(false), &Value::Null)
    );
    assert!(text.contains("replaced by a later start"), "{text}");
    // Another one with other shares is on its own.
    home.evenings("sma-cross", &["TSLA"], &["2026-12-23"]);
    let (json, _) = home.see(&Feed::at("2026-12-23T23:00:00Z")).await;
    assert_eq!(json["strategies"][1]["replaced"], false, "{json:#}");
}

#[tokio::test]
async fn a_new_account_forgets_the_starts_of_the_old_one() {
    let home = Home::with_account("removed");
    home.start(Start {
        at: "2026-12-21T22:00:00Z",
        traded: &["2026-12-21"],
        more: vec![Line::Filled {
            id: "run-1-sma-cross-1".into(),
        }],
        ..Start::default()
    });
    let feed = Feed::at("2026-12-22T23:00:00Z");
    let (json, text) = home.see(&feed).await;
    assert_eq!(
        (&json["strategies"], &json["behind"]),
        (&json!([]), &Value::Null)
    );
    assert!(text.contains("No strategy has run"), "{text}");
    assert!(text.contains("1 earlier start(s)"), "{text}");
    home.evenings("sma-cross", &["AAPL"], &["2026-12-22"]);
    let (json, _) = home.see(&feed).await;
    assert_eq!(json["behind"], false, "{json:#}");

    // Without an account none is made.
    let empty = Home::new("empty");
    let (json, _) = empty.see(&feed).await;
    assert_eq!(json["strategies"], json!([]));
    assert_eq!(empty.files().len(), 0);
}

#[tokio::test]
async fn an_interrupted_start_counts_once_the_next_one_noted_it() {
    let home = Home::with_account("interrupted");
    home.evenings("sma-cross", &["AAPL"], &WEEK[..2]);
    // The start of Thursday placed its order and was gone. The next one saw that in the account.
    let ids = [aapl()];
    let days = Days::claim(&run_days::dir_beside(&home.account()), "sma-cross", &ids);
    let (open_ns, _) = hours_of("AAPL", "2026-12-24");
    days.unwrap().unwrap().note(&ids[0], open_ns, None).unwrap();
    let (json, _) = home.see(&Feed::at("2026-12-24T23:00:00Z")).await;
    assert_eq!(json["behind"], false, "{json:#}");
    assert_eq!(json["strategies"][0]["last_decided_day"], "2026-12-24");

    // A file that cannot be read is said, and the rest is still shown.
    let file = run_days::dir_beside(&home.account()).join("sma-cross.json");
    std::fs::write(file, "{").unwrap();
    let (json, text) = home.see(&Feed::at("2026-12-24T23:00:00Z")).await;
    assert_eq!(json["strategies"][0]["last_decided_day"], "2026-12-23");
    assert!(text.contains("note: cannot read"), "{text}");
}

/// Also while a `run` has the account open and holds its files.
#[tokio::test]
async fn looking_changes_no_file() {
    let home = Home::with_account("only-reads");
    home.evenings("sma-cross", &["AAPL"], &WEEK);
    home.order(
        "run-7-sma-cross-1",
        "AAPL",
        Side::Buy,
        "2026-12-24T22:00:00Z",
    );
    let ids = [aapl()];
    let dir = run_days::dir_beside(&home.account());
    let _on = Days::watch(&dir, "sma-cross", &ids).unwrap().unwrap();
    let _open = PaperBackplane::open(&home.account()).unwrap();
    let before = home.files();
    assert!(before.len() >= 6, "{:?}", before.keys());
    for now in ["2026-12-24T23:00:00Z", "2026-12-28T22:00:00Z"] {
        let (json, _) = home.see(&Feed::at(now)).await;
        let waiting = &json["strategies"][0]["waiting_orders"];
        assert_eq!(waiting.as_array().unwrap().len(), 1, "{json:#}");
        assert_eq!(waiting[0]["qty"], "3");
    }
    assert!(home.files() == before, "a file was changed");
    // Nobody is kept from the shares either.
    drop(_on);
    assert!(Days::claim(&dir, "sma-cross", &ids).unwrap().is_some());
}

/// Normal trading in India ends at 15:30, which is 10:00 UTC, and `run` decides at 16:00.
#[tokio::test]
async fn an_indian_day_is_over_when_run_can_decide_on_it() {
    let start = |at, traded, late, seen| Start {
        symbols: &["INFY.NS"],
        once: false,
        at,
        traded,
        late,
        seen: Some(seen),
        ..Start::default()
    };
    let (early, late) = ("2026-12-28T10:15:00Z", "2026-12-28T10:35:00Z");
    let on = |traded| start("2026-12-22T03:00:00Z", traded, &[], "2026-12-28T10:14:00Z");
    let home = Home::with_account("india-on");
    home.start(on(&WEEK));
    for (now, behind, newest) in [(early, false, "2026-12-24"), (late, true, "2026-12-28")] {
        let (json, text) = home.see(&Feed::at(now)).await;
        assert_eq!(json["behind"], behind, "{now}: {text}");
        let share = &json["strategies"][0]["shares"][0];
        assert_eq!(share["newest_finished_day"], newest);
        assert_eq!(share["missed_days"], json!([]), "{now}: {text}");
    }
    home.start(on(&[
        "2026-12-22",
        "2026-12-23",
        "2026-12-24",
        "2026-12-28",
    ]));
    let (json, _) = home.see(&Feed::at(late)).await;
    assert_eq!(json["behind"], false, "{json:#}");

    // Started at 15:45, it is in time for that day.
    let home = Home::with_account("india-start");
    let monday: &[&str] = &["2026-12-28"];
    let started = |traded, late| start(early, traded, late, "2026-12-28T10:30:00Z");
    home.start(started(&[], &[]));
    for (now, behind) in [("2026-12-28T10:20:00Z", false), (late, true)] {
        let (json, text) = home.see(&Feed::at(now)).await;
        assert_eq!(json["behind"], behind, "{now}: {text}");
        assert_eq!(json["strategies"][0]["last_decided_day"], Value::Null);
    }
    home.start(started(monday, &[]));
    let (json, _) = home.see(&Feed::at(late)).await;
    assert_eq!(json["behind"], false, "{json:#}");
    assert_eq!(json["strategies"][0]["last_decided_day"], "2026-12-28");
    // And a day that it lets pass is missed.
    home.start(started(&[], monday));
    let (json, _) = home.see(&Feed::at("2026-12-29T09:00:00Z")).await;
    assert_eq!(
        json["strategies"][0]["missed_days"],
        json!(monday),
        "{json:#}"
    );
}

/// A minute from just before the start is not one that it let pass. The 30 minutes are for days.
#[tokio::test]
async fn a_minute_before_the_start_in_india_makes_no_missed_day() {
    let home = Home::with_account("india-minutes");
    let minute = Line::Bar(Seen {
        symbol: "AUTO:INFY.NS".into(),
        open_ns: at("2026-12-28T05:19:00Z"),
        close_ns: at("2026-12-28T05:20:00Z") - 1,
        traded: false,
        orders: Vec::new(),
    });
    // From 11:00 to 11:10 in India.
    home.start(Start {
        symbols: &["INFY.NS"],
        resolution: "1m",
        once: false,
        at: "2026-12-28T05:30:00Z",
        stopped: Some("2026-12-28T05:40:00Z"),
        more: vec![minute],
        ..Start::default()
    });
    let (json, text) = home.see(&Feed::at("2026-12-28T06:20:00Z")).await;
    let s = &json["strategies"][0];
    assert_eq!(s["missed_days"], json!([]), "{text}");
    assert_eq!(s["behind"], false, "{text}");
}

#[test]
fn many_missed_days_are_shortened_in_the_text() {
    let days: Vec<NaiveDate> = day("2026-12-01").iter_days().take(12).collect();
    let text = last_days(&days);
    assert!(text.starts_with("2026-12-03, "), "{text}");
    assert!(text.ends_with("2026-12-12 and 2 before them"), "{text}");
}

#[tokio::test]
async fn coins_and_shares_that_never_trade_are_named() {
    for (resolution, warned) in [("1w", true), ("1d", false)] {
        let home = Home::with_account(&format!("coins-{resolution}"));
        let text = "name = \"mix\"\nkind = \"rebalance\"\nevery = \"month\"\n\
                    [weights]\nAAPL = \"20%\"\n\"BTC-USD\" = \"5%\"\n";
        let spec: stockwise_engine::TomlStrategySpec = toml::from_str(text).unwrap();
        let spec = spec.with_symbols(&parse_ids(&["AAPL".into(), "BTC-USD".into()]).unwrap());
        let (started_ns, risk) = (at("2026-12-28T12:00:00Z"), WorkspaceConfig::default().risk);
        let file = Some(text.to_string());
        let settings = Settings::of(
            started_ns,
            "./mix.toml",
            file,
            None,
            &spec,
            resolution,
            risk,
        );
        let dir = run_log::dir_beside(&home.account());
        std::fs::create_dir_all(&dir).unwrap();
        let line = serde_json::to_string(&Line::Start(Box::new(settings))).unwrap();
        std::fs::write(dir.join(format!("{started_ns}-1.jsonl")), line).unwrap();
        let mut feed = Feed::at("2026-12-28T12:05:00Z");
        feed.down = true;
        let (json, text) = home.see(&feed).await;
        let note = "`mix`: this basket will never trade";
        assert_eq!(json["notes"].to_string().contains(note), warned, "{json:#}");
        assert_eq!(text.contains("never trade"), warned, "{text}");
    }
}

#[tokio::test]
async fn a_paused_strategy_is_named_and_can_be_up_to_date() {
    let home = Home::with_account("paused");
    home.evenings("sma-cross", &["AAPL"], &WEEK);
    home.evenings("breakout", &["AAPL"], &WEEK[..2]);
    let pauses = Pauses::beside(&home.account());
    pauses
        .pause("breakout", at("2026-12-21T09:30:00Z"))
        .unwrap();
    pauses
        .resume("breakout", at("2026-12-22T09:30:00Z"))
        .unwrap();
    pauses
        .pause("sma-cross", at("2026-12-23T09:30:00Z"))
        .unwrap();
    let feed = Feed::at("2026-12-24T23:00:00Z");
    let (json, text) = home.ask(&feed, Some("sma-cross")).await.unwrap();
    let state = &json["strategies"][0];
    assert_eq!(state["paused_since"], "2026-12-23T09:30:00Z");
    assert_eq!(state["behind"], false);
    assert!(
        text.contains("paused       since 2026-12-23 09:30 UTC: it buys nothing"),
        "{text}"
    );
    let (json, text) = home.ask(&feed, Some("breakout")).await.unwrap();
    assert_eq!(json["strategies"][0]["paused_since"], Value::Null);
    assert!(!text.contains("paused"), "{text}");

    std::fs::write(home.account().with_file_name("paused.json"), "{").unwrap();
    let (json, _) = home.see(&feed).await;
    let notes = json["notes"].as_array().unwrap();
    let told = notes
        .iter()
        .filter(|n| n.to_string().contains("no strategy buys"));
    assert_eq!(told.count(), 1, "{json:#}");
}

/// The same strategy in two accounts: one is up to date, and the other one is not hidden by it.
#[tokio::test]
async fn every_account_has_its_own_state() {
    let (usual, trend) = (
        Home::with_account("in-usual"),
        Home::with_account("in-trend"),
    );
    usual.evenings("sma-cross", &["AAPL"], &WEEK);
    trend.evenings("sma-cross", &["AAPL"], &WEEK[..1]);
    trend.evenings("rsi-reversion", &["MSFT"], &WEEK[1..]);
    let accounts = [
        Account {
            name: None,
            path: usual.account(),
        },
        Account {
            name: Some("trend".into()),
            path: trend.account(),
        },
    ];
    let feed = Feed::at("2026-12-24T23:00:00Z");
    let before = (usual.files(), trend.files());
    let ask = async |accounts: &[Account], typed| {
        let status =
            status_of_all(&feed, accounts, typed, feed.now_ns, &ExtraDays::default()).await?;
        let text = human(&status, feed.now_ns);
        anyhow::Ok((serde_json::to_value(&status)?, text))
    };
    let (json, text) = ask(&accounts, None).await.unwrap();
    assert_eq!(json["behind"], true, "{json:#}");
    let states = json["strategies"].as_array().unwrap().iter();
    let states: Vec<_> = states
        .map(|s| {
            (
                s["account"].as_str().unwrap(),
                s["strategy"].as_str().unwrap(),
                s["behind"].as_bool(),
            )
        })
        .collect();
    assert_eq!(
        states,
        [
            ("usual", "sma-cross", Some(false)),
            ("trend", "rsi-reversion", Some(false)),
            ("trend", "sma-cross", Some(true)),
        ]
    );
    assert!(
        text.contains("sma-cross (1d) in the usual account: up to date"),
        "{text}"
    );
    assert!(
        text.contains("sma-cross (1d) in the account trend: BEHIND"),
        "{text}"
    );

    // One strategy, one account, and one that no account has.
    let (json, _) = ask(&accounts, Some("rsi-reversion")).await.unwrap();
    assert_eq!(json["strategies"].as_array().unwrap().len(), 1, "{json:#}");
    assert_eq!(json["behind"], false);
    let (json, _) = ask(&accounts[..1], None).await.unwrap();
    assert_eq!(json["behind"], false);
    let why = format!("{:#}", ask(&accounts, Some("breakout")).await.unwrap_err());
    assert!(
        why.contains("usual, trend") && why.contains("not traded"),
        "{why}"
    );
    assert!(before == (usual.files(), trend.files()), "it only reads");
}

struct HolidayFeed {
    now_ns: i64,
    bars: Vec<(&'static str, i64, i64)>,
    quote_ts_ns: Option<i64>,
    quote_session: SessionState,
}

#[async_trait]
impl MarketFeed for HolidayFeed {
    fn id(&self) -> &str {
        "holiday-feed"
    }

    async fn fetch_quote(&self, id: &InstrumentId) -> Result<Tick, VenueError> {
        let Some(ts_ns) = self.quote_ts_ns else {
            return Err(VenueError::Disconnected("no quote".into()));
        };
        Ok(Tick {
            instrument: id.clone(),
            ts_ns,
            last: Price::try_new(dec!(100)).unwrap(),
            size: Qty::new(dec!(1)),
            bid: None,
            ask: None,
            session: self.quote_session,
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

    async fn fetch_bars_between(
        &self,
        id: &InstrumentId,
        _: &str,
        from_ns: i64,
        _: i64,
    ) -> Result<Vec<Bar>, VenueError> {
        let price = Price::try_new(dec!(100)).unwrap();
        Ok(self
            .bars
            .iter()
            .filter(|(_, open, _)| *open >= from_ns)
            .map(|(_, open, close)| Bar {
                instrument: id.clone(),
                open_ts_ns: *open,
                close_ts_ns: *close,
                open: price,
                high: price,
                low: price,
                close: price,
                volume: dec!(1000),
            })
            .collect())
    }
}

async fn see_any(home: &Home, feed: &HolidayFeed, extra: &ExtraDays) -> (Value, String) {
    let st = status(feed, &home.account(), None, feed.now_ns, extra)
        .await
        .unwrap();
    let text = human(&st, feed.now_ns);
    (serde_json::to_value(&st).unwrap(), text)
}

#[tokio::test]
async fn known_holiday_is_not_missed_and_price_wins_over_list() {
    let extra = ExtraDays::default();
    let home = Home::with_account("status-known-holiday");
    home.evenings("sma-cross", &["NYSE:IBM"], &["2027-07-02"]);
    let fri = hours_of("NYSE:IBM", "2027-07-02");
    let mon = hours_of("NYSE:IBM", "2027-07-05");
    // Real holiday: no bar, no quote -> up to date, not missed.
    let closed = HolidayFeed {
        now_ns: at("2027-07-05T21:30:00Z"),
        bars: vec![("2027-07-02", fri.0, fri.1)],
        quote_ts_ns: Some(fri.1),
        quote_session: SessionState::Regular,
    };
    let (json, _) = see_any(&home, &closed, &extra).await;
    assert_eq!(json["behind"], false, "{json:#}");
    assert_eq!(json["strategies"][0]["missed_days"], json!([]));

    // Price wins (bar exists on listed holiday): behind is true.
    let with_bar = HolidayFeed {
        now_ns: at("2027-07-05T21:30:00Z"),
        bars: vec![("2027-07-02", fri.0, fri.1), ("2027-07-05", mon.0, mon.1)],
        quote_ts_ns: Some(mon.1),
        quote_session: SessionState::Regular,
    };
    let (json, _) = see_any(&home, &with_bar, &extra).await;
    assert_eq!(json["behind"], true, "{json:#}");
    assert_eq!(
        json["strategies"][0]["shares"][0]["newest_finished_day"],
        "2027-07-05"
    );

    // Price wins (no bar yet, regular quote on listed holiday): behind is true.
    let with_quote = HolidayFeed {
        now_ns: at("2027-07-05T21:30:00Z"),
        bars: vec![("2027-07-02", fri.0, fri.1)],
        quote_ts_ns: Some(at("2027-07-05T19:00:00Z")),
        quote_session: SessionState::Regular,
    };
    let (json, _) = see_any(&home, &with_quote, &extra).await;
    assert_eq!(json["behind"], true, "{json:#}");
    assert_eq!(
        json["strategies"][0]["shares"][0]["newest_finished_day"],
        "2027-07-05"
    );
}

#[tokio::test]
async fn a_regular_quote_opens_the_listed_holiday_it_is_from() {
    use stockwise_bus::holidays::{ExtraDay, HolidayScope};
    // Tuesday is in the list too.
    let extra = ExtraDays::new(vec![ExtraDay {
        scope: HolidayScope::Nyse,
        date: day("2027-07-06"),
        name: "User Holiday".into(),
        session: None,
    }]);
    let home = Home::with_account("status-holiday-quote");
    home.evenings("sma-cross", &["NYSE:IBM"], &["2027-07-01"]);
    let thu = hours_of("NYSE:IBM", "2027-07-01");
    let fri = hours_of("NYSE:IBM", "2027-07-02");
    let see = async |now: &str, quote: &str, bars: Vec<(&'static str, i64, i64)>| {
        let feed = HolidayFeed {
            now_ns: at(now),
            bars,
            quote_ts_ns: Some(at(quote)),
            quote_session: SessionState::Regular,
        };
        see_any(&home, &feed, &extra).await.0["strategies"][0].clone()
    };
    let (thursday, friday) = (("2027-07-01", thu.0, thu.1), ("2027-07-02", fri.0, fri.1));
    // A quote from Monday on Tuesday evening, with Friday's close and without it.
    for bars in [vec![thursday, friday], vec![thursday]] {
        let seen = see("2027-07-06T21:30:00Z", "2027-07-05T20:00:00Z", bars).await;
        let newest = &seen["shares"][0]["newest_finished_day"];
        assert_eq!(newest, "2027-07-05", "{seen:#}");
    }
    // While Monday's market is open it is too late for Friday; before that the list counts.
    let bars = || vec![thursday, friday];
    let seen = see("2027-07-05T15:00:00Z", "2027-07-05T14:55:00Z", bars()).await;
    assert_eq!(seen["start_before"], Value::Null, "{seen:#}");
    let seen = see("2027-07-05T12:00:00Z", "2027-07-02T20:00:00Z", bars()).await;
    assert_eq!(seen["start_before"], "2027-07-07T13:30:00Z", "{seen:#}");
}

#[tokio::test]
async fn listed_weekend_session_is_counted_by_run_status() {
    let extra = ExtraDays::default();
    let home = Home::with_account("status-budget-sunday");
    home.evenings("sma-cross", &["INFY.NS"], &["2026-01-30"]);
    let fri = hours_of("INFY.NS", "2026-01-30");
    let sun = (at("2026-02-01T03:45:00Z"), at("2026-02-01T10:00:00Z"));
    let feed = HolidayFeed {
        now_ns: at("2026-02-01T11:00:00Z"),
        bars: vec![("2026-01-30", fri.0, fri.1), ("2026-02-01", sun.0, sun.1)],
        quote_ts_ns: Some(sun.1),
        quote_session: SessionState::Regular,
    };
    let (json, _) = see_any(&home, &feed, &extra).await;
    assert_eq!(json["behind"], true, "{json:#}");
    assert_eq!(
        json["strategies"][0]["shares"][0]["newest_finished_day"],
        "2026-02-01"
    );
    home.start(Start {
        name: "sma-cross",
        symbols: &["INFY.NS"],
        at: "2026-02-01T10:45:00Z",
        traded: &["2026-02-01"],
        ..Start::default()
    });
    let (json, _) = see_any(&home, &feed, &extra).await;
    assert_eq!(json["behind"], false, "{json:#}");
}

#[tokio::test]
async fn user_holidays_and_list_ended_note_work_in_run_status() {
    use stockwise_bus::holidays::{ExtraDay, HolidayScope, SpecialSession};
    let home = Home::with_account("status-user-and-2028");
    home.evenings("sma-cross", &["NASDAQ:AAPL"], &["2027-04-13"]);
    let tue = hours_of("NASDAQ:AAPL", "2027-04-13");
    let extra = ExtraDays::new(vec![
        ExtraDay {
            scope: HolidayScope::Nasdaq,
            date: day("2027-04-14"),
            name: "User Holiday".into(),
            session: None,
        },
        ExtraDay {
            scope: HolidayScope::Nasdaq,
            date: day("2027-04-17"),
            name: "User Sat".into(),
            session: Some(SpecialSession {
                name: "User Sat".into(),
                open_minute: Some(10 * 60),
                close_minute: Some(12 * 60),
            }),
        },
    ]);
    let feed = HolidayFeed {
        now_ns: at("2027-04-14T22:00:00Z"),
        bars: vec![("2027-04-13", tue.0, tue.1)],
        quote_ts_ns: Some(tue.1),
        quote_session: SessionState::Regular,
    };
    let (json, _) = see_any(&home, &feed, &extra).await;
    assert_eq!(json["behind"], false, "{json:#}");

    // User-added Saturday special session is counted when it closes.
    let sat_feed = HolidayFeed {
        now_ns: at("2027-04-17T17:00:00Z"),
        bars: vec![
            ("2027-04-13", tue.0, tue.1),
            (
                "2027-04-17",
                at("2027-04-17T14:00:00Z"),
                at("2027-04-17T16:00:00Z"),
            ),
        ],
        quote_ts_ns: Some(at("2027-04-17T16:00:00Z")),
        quote_session: SessionState::Regular,
    };
    let (json, _) = see_any(&home, &sat_feed, &extra).await;
    assert_eq!(json["behind"], true, "{json:#}");
    assert_eq!(
        json["strategies"][0]["shares"][0]["newest_finished_day"],
        "2027-04-17"
    );

    let home_2028 = Home::with_account("status-ended-2028");
    home_2028.evenings("sma-cross", &["NYSE:IBM", "INFY.NS"], &["2028-01-03"]);
    let feed_2028 = HolidayFeed {
        now_ns: at("2028-01-03T22:00:00Z"),
        bars: vec![(
            "2028-01-03",
            hours_of("NYSE:IBM", "2028-01-03").0,
            hours_of("NYSE:IBM", "2028-01-03").1,
        )],
        quote_ts_ns: Some(at("2028-01-03T21:00:00Z")),
        quote_session: SessionState::Regular,
    };
    let (json, text) = see_any(&home_2028, &feed_2028, &ExtraDays::default()).await;
    let notes = json["notes"].as_array().unwrap();
    assert_eq!(
        notes
            .iter()
            .filter(|n| n.to_string().contains("NSE holiday list ended after 2027"))
            .count(),
        1,
        "{text}"
    );
    assert_eq!(
        notes
            .iter()
            .filter(|n| n.to_string().contains("NYSE holiday list ended after 2027"))
            .count(),
        1,
        "{text}"
    );
}

#[tokio::test]
async fn user_holidays_and_weekend_sessions_count_in_every_account() {
    use stockwise_bus::holidays::{ExtraDay, HolidayScope, SpecialSession};
    let (usual, trend) = (
        Home::with_account("hol-usual"),
        Home::with_account("hol-trend"),
    );
    usual.evenings("sma-cross", &["NASDAQ:AAPL"], &["2027-04-13"]);
    trend.evenings("sma-cross", &["NASDAQ:AAPL"], &["2027-04-13"]);
    let accounts = [
        Account {
            name: None,
            path: usual.account(),
        },
        Account {
            name: Some("trend".into()),
            path: trend.account(),
        },
    ];
    let extra = ExtraDays::new(vec![
        ExtraDay {
            scope: HolidayScope::Nasdaq,
            date: day("2027-04-14"),
            name: "User Holiday".into(),
            session: None,
        },
        ExtraDay {
            scope: HolidayScope::Nasdaq,
            date: day("2027-04-17"),
            name: "User Sat".into(),
            session: Some(SpecialSession {
                name: "User Sat".into(),
                open_minute: Some(10 * 60),
                close_minute: Some(12 * 60),
            }),
        },
    ]);
    let tue = hours_of("NASDAQ:AAPL", "2027-04-13");
    let holiday_feed = HolidayFeed {
        now_ns: at("2027-04-14T22:00:00Z"),
        bars: vec![("2027-04-13", tue.0, tue.1)],
        quote_ts_ns: Some(tue.1),
        quote_session: SessionState::Regular,
    };
    let st = status_of_all(&holiday_feed, &accounts, None, holiday_feed.now_ns, &extra)
        .await
        .unwrap();
    let json = serde_json::to_value(&st).unwrap();
    assert_eq!(json["behind"], false, "{json:#}");
    assert_eq!(json["strategies"][0]["behind"], false, "{json:#}");
    assert_eq!(json["strategies"][1]["behind"], false, "{json:#}");

    // On a user-added Saturday session, only the account that decided on it is up to date.
    usual.start(Start {
        name: "sma-cross",
        symbols: &["NASDAQ:AAPL"],
        at: "2027-04-17T16:30:00Z",
        traded: &["2027-04-17"],
        ..Start::default()
    });
    let sat_feed = HolidayFeed {
        now_ns: at("2027-04-17T17:00:00Z"),
        bars: vec![
            ("2027-04-13", tue.0, tue.1),
            (
                "2027-04-17",
                at("2027-04-17T14:00:00Z"),
                at("2027-04-17T16:00:00Z"),
            ),
        ],
        quote_ts_ns: Some(at("2027-04-17T16:00:00Z")),
        quote_session: SessionState::Regular,
    };
    let st = status_of_all(&sat_feed, &accounts, None, sat_feed.now_ns, &extra)
        .await
        .unwrap();
    let json = serde_json::to_value(&st).unwrap();
    assert_eq!(json["behind"], true, "{json:#}");
    assert_eq!(json["strategies"][0]["account"], "usual");
    assert_eq!(json["strategies"][0]["behind"], false, "{json:#}");
    assert_eq!(json["strategies"][1]["account"], "trend");
    assert_eq!(json["strategies"][1]["behind"], true, "{json:#}");
}

/// The days of `NASDAQ` in the settings count for a share that was typed with that exchange.
#[tokio::test]
async fn the_typed_exchange_chooses_the_holidays() {
    use stockwise_bus::holidays::{ExtraDay, HolidayScope};
    let extra = ExtraDays::new(vec![ExtraDay {
        scope: HolidayScope::Nasdaq,
        date: day("2027-04-14"),
        name: "User Holiday".into(),
        session: None,
    }]);
    let home = Home::with_account("status-typed-exchange");
    home.evenings("sma-cross", &["NASDAQ:AAPL"], &["2027-04-12"]);
    let mon = hours_of("NASDAQ:AAPL", "2027-04-12");
    let tue = hours_of("NASDAQ:AAPL", "2027-04-13");
    let feed = HolidayFeed {
        now_ns: at("2027-04-14T15:00:00Z"),
        bars: vec![("2027-04-12", mon.0, mon.1), ("2027-04-13", tue.0, tue.1)],
        quote_ts_ns: Some(tue.1),
        quote_session: SessionState::Regular,
    };
    let (json, _) = see_any(&home, &feed, &extra).await;
    let before = &json["strategies"][0]["start_before"];
    assert_eq!(before, "2027-04-15T13:30:00Z", "{json:#}");
}

/// A quote from after the close does not say whether the market was open.
#[tokio::test]
async fn a_missing_close_is_in_doubt_without_a_regular_quote() {
    let home = Home::with_account("status-post-market");
    home.evenings("sma-cross", &["NYSE:IBM"], &["2027-06-01"]);
    let tue = hours_of("NYSE:IBM", "2027-06-01");
    let feed = HolidayFeed {
        now_ns: at("2027-06-02T20:30:00Z"),
        bars: vec![("2027-06-01", tue.0, tue.1)],
        quote_ts_ns: Some(at("2027-06-02T20:29:00Z")),
        quote_session: SessionState::PostMarket,
    };
    let (json, _) = see_any(&home, &feed, &ExtraDays::default()).await;
    assert_eq!(json["behind"], Value::Null, "{json:#}");
}

/// Two strategies trade one share, and only one names its exchange. Each has the holidays of what was typed.
#[tokio::test]
async fn one_share_typed_in_two_ways_has_two_calendars() {
    let home = Home::with_account("status-two-calendars");
    for (name, share, at) in [
        ("sma-cross", "NASDAQ:AAPL", "2027-07-02T22:00:00Z"),
        ("breakout", "AAPL", "2027-07-02T22:10:00Z"),
    ] {
        home.start(Start {
            name,
            symbols: &[share],
            at,
            traded: &["2027-07-02"],
            ..Start::default()
        });
    }
    let fri = hours_of("NASDAQ:AAPL", "2027-07-02");
    // On Monday evening, a holiday only in the list of NYSE, there is no answer about that day.
    let feed = HolidayFeed {
        now_ns: at("2027-07-05T21:00:00Z"),
        bars: vec![("2027-07-02", fri.0, fri.1)],
        quote_ts_ns: None,
        quote_session: SessionState::Regular,
    };
    let (json, _) = see_any(&home, &feed, &ExtraDays::default()).await;
    let behind = |name: &str| {
        let mut all = json["strategies"].as_array().unwrap().iter();
        all.find(|s| s["strategy"] == name).unwrap()["behind"].clone()
    };
    assert_eq!(behind("breakout"), false, "{json:#}");
    assert_eq!(behind("sma-cross"), Value::Null, "{json:#}");
}
