//! Daily US prices from Massive when Yahoo fails, against local imitations of both. The answers are made
//! up in the shape of Massive's public documentation.

use chrono::{DateTime, Datelike, TimeDelta, Weekday};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use stockwise_types::{Bar, InstrumentId, Price};
use stockwise_vault::{SegmentKind, Vault};
use stockwise_venues::feeds::massive::oldest_ns;
use stockwise_venues::history::{
    DAY_NS, Note, Reporter, day_of, load_with_lead, now_ns, saved_dividends,
};
use stockwise_venues::{
    Backup, BinanceFeed, CoinbaseFeed, Instead, KeylessRouter, MarketFeed, MassiveCredentials,
    MassiveFeed, YahooFeed,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const D1: SegmentKind = SegmentKind::Bars1d;
const KEY: &str = "made-up-key-123";
/// Nothing listens there. On Windows it takes two seconds or more to find that out, so a test that measures time
/// uses [`refusing`] instead.
const GONE: &str = "http://127.0.0.1:1";

type Seen = Arc<Mutex<Vec<(Instant, String)>>>;

/// A server that answers each request with what `reply` makes of its head.
async fn server(reply: impl Fn(&str) -> (u16, Value) + Send + 'static) -> (String, Seen) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Seen::default();
    let kept = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut head = vec![0_u8; 8192];
            let read = socket.read(&mut head).await.unwrap_or(0);
            let at = Instant::now();
            let head = String::from_utf8_lossy(&head[..read]).into_owned();
            let (status, body) = reply(&head);
            kept.lock().unwrap().push((at, head));
            let body = body.to_string();
            let answer = format!(
                "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(answer.as_bytes()).await;
        }
    });
    (url, seen)
}

/// A Yahoo that refuses every request at once.
async fn refusing() -> String {
    server(|_| (403, json!("no"))).await.0
}

/// Massive with a close of 200 on every weekday, one dividend 100 days ago, and nothing for `NONE`.
fn massive(head: &str) -> (u16, Value) {
    if head.contains("NONE") {
        return (
            200,
            json!({ "status": "OK", "adjusted": true, "resultsCount": 0 }),
        );
    }
    let today = DateTime::from_timestamp_nanos(now_ns()).date_naive();
    if head.contains("/stocks/v1/dividends") {
        let day = (today - TimeDelta::days(100)).to_string();
        return (
            200,
            json!({ "status": "OK", "results": [{
                "ex_dividend_date": day, "currency": "USD",
                "cash_amount": 4, "split_adjusted_cash_amount": 1.5
            }] }),
        );
    }
    let first = DateTime::from_timestamp_nanos(oldest_ns(now_ns())).date_naive();
    let days = first.iter_days().take_while(|day| *day <= today);
    let open = days.filter(|day| !matches!(day.weekday(), Weekday::Sat | Weekday::Sun));
    let rows: Vec<Value> = open
        .map(|day| {
            // 02:00 UTC is the evening before in New York, in summer and in winter.
            let stamp = day
                .and_hms_opt(2, 0, 0)
                .unwrap()
                .and_utc()
                .timestamp_millis();
            json!({ "t": stamp, "o": 199, "h": 201.5, "l": 198.25, "c": 200, "v": 1000 })
        })
        .collect();
    (
        200,
        json!({ "status": "OK", "adjusted": true, "results": rows }),
    )
}

struct Place(PathBuf, Vault);

impl Place {
    fn new(tag: &str) -> Self {
        let name = format!("stockwise-second-source-{tag}-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        let vault = Vault::open(&dir).unwrap();
        Self(dir, vault)
    }

    /// Save weekdays from Yahoo, each with a close of 100.
    fn save(&self, id: &InstrumentId, from_ns: i64, to_ns: i64) {
        let price = |p| Price::try_new(p).unwrap();
        let days = (from_ns.div_euclid(DAY_NS)..=to_ns.div_euclid(DAY_NS)).map(|d| d * DAY_NS);
        let bars: Vec<Bar> = days
            .filter(|day| {
                let day = DateTime::from_timestamp_nanos(*day).weekday();
                !matches!(day, Weekday::Sat | Weekday::Sun)
            })
            .map(|day| Bar {
                instrument: id.clone(),
                open_ts_ns: day + DAY_NS * 29 / 48,
                close_ts_ns: day + DAY_NS * 42 / 48 - 1,
                open: price(dec!(100)),
                high: price(dec!(100)),
                low: price(dec!(100)),
                close: price(dec!(100)),
                volume: dec!(1),
            })
            .collect();
        self.1.write_bars(id, D1, &bars).unwrap();
    }

    fn closes(&self, id: &InstrumentId) -> Vec<Decimal> {
        closes(&self.1.read_bars(id, D1, i64::MIN, i64::MAX).unwrap())
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn closes(bars: &[Bar]) -> Vec<Decimal> {
    let mut all: Vec<Decimal> = bars.iter().map(|b| b.close.as_decimal()).collect();
    all.dedup();
    all
}

fn id(raw: &str) -> InstrumentId {
    raw.parse().unwrap()
}

fn feed(url: &str, place: &Place, window: Duration) -> MassiveFeed {
    let key: MassiveCredentials = serde_json::from_value(json!({ "api_key": KEY })).unwrap();
    MassiveFeed::with_base_url(url, key, &place.0.join("massive"), window).unwrap()
}

fn router(yahoo: &str, place: &Place, second: Option<MassiveFeed>) -> KeylessRouter {
    KeylessRouter::from_feeds(
        BinanceFeed::with_base_url(GONE).unwrap(),
        CoinbaseFeed::with_base_url(GONE).unwrap(),
        YahooFeed::with_base_url(yahoo).unwrap(),
    )
    .with_backup(Backup::with_feed(&place.0, second))
}

#[derive(Default)]
struct Notes {
    instead: Mutex<Vec<Instead>>,
    said: Mutex<Vec<String>>,
}

impl Reporter for Notes {
    fn note(&self, note: Note<'_>) {
        let text = match note {
            Note::Instead { instead, .. } => {
                return self.instead.lock().unwrap().push(instead.clone());
            }
            Note::NotInstead { why, .. } => format!("not instead: {why}"),
            Note::Stale { error, .. } => format!("stale: {error:#}"),
            Note::Waiting { .. } => "waits".into(),
            Note::NoLead { error, .. } => format!("no lead: {error:#}"),
            _ => return,
        };
        self.said.lock().unwrap().push(text);
    }
}

/// `(bars, the other source, the notes)`, or the error.
async fn load(
    router: &KeylessRouter,
    place: &Place,
    symbol: &str,
    from: Option<i64>,
    lead_days: i64,
) -> (anyhow::Result<Vec<Bar>>, Vec<Instead>, Vec<String>) {
    let notes = Notes::default();
    let range = (from, None);
    let lead = lead_days * DAY_NS;
    let bars = load_with_lead(router, &place.1, &id(symbol), D1, range, lead, &notes).await;
    (
        bars,
        notes.instead.into_inner().unwrap(),
        notes.said.into_inner().unwrap(),
    )
}

const QUICK: Duration = Duration::from_millis(1);

fn days_ago(days: i64) -> i64 {
    now_ns() - days * DAY_NS
}

#[tokio::test]
async fn a_whole_series_comes_from_massive_when_yahoo_is_away() {
    let place = Place::new("whole");
    let ko = id("KO");
    // Yahoo's prices up to a month ago.
    place.save(&ko, days_ago(200), days_ago(30));
    let (url, seen) = server(massive).await;
    let router = router(GONE, &place, Some(feed(&url, &place, QUICK)));
    let from = days_ago(150);
    let (bars, instead, said) = load(&router, &place, "KO", Some(from), 20).await;
    let bars = bars.unwrap();

    // Not one of the saved ones among them, and the saved ones are as before.
    assert_eq!(closes(&bars), [dec!(200)]);
    assert_eq!(place.closes(&ko), [dec!(100)]);
    assert!(bars[0].open_ts_ns < from, "with the days before");
    assert_eq!(said, [""; 0]);
    assert_eq!(instead.len(), 1);
    assert_eq!(
        (instead[0].source.as_str(), instead[0].instead_of.as_str()),
        ("massive", "yahoo")
    );
    assert_eq!(instead[0].last_day, day_of(bars.last().unwrap().open_ts_ns));
    let text = instead[0].text();
    assert!(
        text.starts_with(
            "Yahoo Finance could not be reached, so the daily prices of KO are from Massive, up to 20"
        ),
        "{text}"
    );

    // Dividends in the units of these prices, from the same place.
    let vault = router.backup().unwrap().vault_of(&place.1, true);
    let (paid, complete) = saved_dividends(vault, &ko, D1, &bars).unwrap();
    assert!(complete);
    assert_eq!(paid.len(), 1);
    assert_eq!(paid[0].amount, dec!(1.5));
    let (none, _) = saved_dividends(&place.1, &ko, D1, &bars).unwrap();
    assert!(none.is_empty());

    // One request for bars and one for dividends, with the key in the header alone.
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "{seen:?}");
    for (_, head) in seen.iter() {
        let (line, rest) = head.split_once("\r\n").unwrap();
        assert!(line.starts_with("GET ") && !line.contains(KEY), "{line}");
        assert!(rest.contains(&format!("Bearer {KEY}")), "{rest}");
    }
    assert!(seen[0].1.contains("/v2/aggs/ticker/KO/range/1/day/"));
    assert!(seen[0].1.contains("adjusted=true"));
}

#[tokio::test]
async fn saved_prices_of_massive_cost_no_request_the_next_time() {
    let place = Place::new("again");
    let (url, seen) = server(massive).await;
    // Ends in the past, so that nothing new can be missing.
    let (from, to) = (Some(days_ago(90)), Some(days_ago(30)));
    for _ in 0..2 {
        let router = router(GONE, &place, Some(feed(&url, &place, QUICK)));
        let notes = Notes::default();
        let bars = load_with_lead(&router, &place.1, &id("KO"), D1, (from, to), 0, &notes)
            .await
            .unwrap();
        assert_eq!(closes(&bars), [dec!(200)]);
        assert_eq!(notes.instead.into_inner().unwrap().len(), 1);
    }
    assert_eq!(seen.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn without_a_key_everything_is_as_before() {
    let place = Place::new("no-key");
    let router = router(GONE, &place, None);
    let from = Some(days_ago(100));
    let (none, instead, said) = load(&router, &place, "KO", from, 0).await;
    let error = format!("{:#}", none.unwrap_err());
    assert!(
        error.starts_with("no local vault bars: failed to fetch"),
        "{error}"
    );
    assert!(instead.is_empty() && said.is_empty(), "{said:?}");

    place.save(&id("KO"), days_ago(100), days_ago(10));
    let (bars, instead, said) = load(&router, &place, "KO", from, 0).await;
    assert_eq!(closes(&bars.unwrap()), [dec!(100)]);
    assert!(instead.is_empty());
    assert_eq!(said.len(), 1);
    assert!(said[0].starts_with("stale: "), "{said:?}");
    assert!(!place.0.join("massive").exists());
}

#[tokio::test]
async fn an_unknown_symbol_and_a_share_from_elsewhere_ask_nobody_else() {
    let place = Place::new("unknown");
    let unknown = json!({"chart": {"result": null, "error": {"code": "Not Found"}}});
    let (yahoo, _) = server(move |_| (404, unknown.clone())).await;
    let (url, seen) = server(massive).await;
    let from = Some(days_ago(100));
    let known = router(&yahoo, &place, Some(feed(&url, &place, QUICK)));
    let (none, instead, said) = load(&known, &place, "KOO", from, 0).await;
    assert!(none.is_err() && instead.is_empty() && said.is_empty());
    let away = router(GONE, &place, Some(feed(&url, &place, QUICK)));
    for symbol in ["INFY.NS", "^GSPC", "BTC-USD"] {
        let (none, instead, said) = load(&away, &place, symbol, from, 0).await;
        assert!(
            none.is_err() && instead.is_empty() && said.is_empty(),
            "{symbol}"
        );
    }
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_refusal_of_yahoo_is_a_failure_too() {
    let place = Place::new("refused");
    let yahoo = refusing().await;
    let (url, _) = server(massive).await;
    let router = router(&yahoo, &place, Some(feed(&url, &place, QUICK)));
    let (bars, instead, _) = load(&router, &place, "KO", Some(days_ago(50)), 0).await;
    assert_eq!(closes(&bars.unwrap()), [dec!(200)]);
    assert_eq!(instead[0].reason, "Yahoo Finance refused the request");
}

#[tokio::test]
async fn a_longer_period_than_two_years_is_refused_and_not_shortened() {
    let place = Place::new("long");
    let (url, seen) = server(massive).await;
    let router = router(GONE, &place, Some(feed(&url, &place, QUICK)));
    let oldest = day_of(oldest_ns(now_ns()));
    let (none, instead, said) = load(&router, &place, "KO", Some(days_ago(900)), 0).await;
    assert!(none.is_err() && instead.is_empty());
    let why = format!(
        "not instead: Massive's free plan has the last two years only; `--from {oldest}` or a later day \
         would use it"
    );
    assert_eq!(said, [why.as_str()]);

    // The same for a longer saved history, which is used as before.
    place.save(&id("KO"), days_ago(900), days_ago(10));
    let (bars, instead, said) = load(&router, &place, "KO", None, 0).await;
    assert_eq!(closes(&bars.unwrap()), [dec!(100)]);
    assert!(instead.is_empty());
    assert_eq!(said[0], why);
    assert!(said[1].starts_with("stale: "), "{said:?}");
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn without_a_start_it_gives_two_years_and_says_so() {
    let place = Place::new("no-start");
    let (url, _) = server(massive).await;
    let router = router(GONE, &place, Some(feed(&url, &place, QUICK)));
    let (bars, instead, _) = load(&router, &place, "KO", None, 50).await;
    let first = day_of(bars.unwrap()[0].open_ts_ns);
    assert_eq!(instead[0].starts.as_deref(), Some(first.as_str()));
    let said = format!("so they start on {first}");
    assert!(instead[0].text().ends_with(&said), "{}", instead[0].text());
}

#[tokio::test]
async fn when_massive_fails_too_the_saved_prices_stay_in_use() {
    for (status, why) in [
        (
            401,
            "Massive refused the API key; `stockwise venue login massive` saves another one",
        ),
        (
            403,
            "Massive says that your plan does not include these prices",
        ),
        (429, "Massive got too many requests; try again later"),
        (500, "Massive answered with an error (HTTP 500)"),
    ] {
        let place = Place::new(&format!("both-{status}"));
        place.save(&id("KO"), days_ago(100), days_ago(10));
        // A server that repeats the key.
        let (url, _) = server(move |_| (status, json!({ "error": KEY }))).await;
        let router = router(GONE, &place, Some(feed(&url, &place, QUICK)));
        let (bars, instead, said) = load(&router, &place, "KO", Some(days_ago(90)), 0).await;
        assert_eq!(closes(&bars.unwrap()), [dec!(100)], "{status}");
        assert!(instead.is_empty());
        assert_eq!(said[0], format!("not instead: {why}"));
        assert!(!format!("{said:?}").contains(KEY));
    }
}

#[tokio::test]
async fn no_prices_there_or_only_older_ones_do_not_take_over() {
    let place = Place::new("none");
    let (url, _) = server(massive).await;
    let first = router(GONE, &place, Some(feed(&url, &place, QUICK)));
    let (none, _, said) = load(&first, &place, "NONE", Some(days_ago(90)), 0).await;
    assert!(none.is_err());
    assert_eq!(
        said,
        ["not instead: Massive has no daily prices of it for that time"]
    );

    let place = Place::new("older");
    place.save(&id("KO"), days_ago(100), days_ago(1));
    // The same without its last month.
    let (url, _) = server(|head| {
        let (status, mut answer) = massive(head);
        if let Some(rows) = answer["results"]
            .as_array_mut()
            .filter(|rows| rows.len() > 30)
        {
            rows.truncate(rows.len() - 22);
        }
        (status, answer)
    })
    .await;
    let router = router(GONE, &place, Some(feed(&url, &place, QUICK)));
    let (bars, instead, said) = load(&router, &place, "KO", Some(days_ago(90)), 0).await;
    assert_eq!(closes(&bars.unwrap()), [dec!(100)]);
    assert!(instead.is_empty());
    assert_eq!(
        said[0],
        "not instead: the prices of Massive are older than the saved ones"
    );
}

#[tokio::test]
async fn a_minute_never_has_more_than_five_requests() {
    let place = Place::new("limit");
    let (url, seen) = server(massive).await;
    let yahoo = refusing().await;
    let window = Duration::from_secs(3);
    // Another command counts for the same key.
    for symbols in [["KO", "PEP"], ["AAPL", "MSFT"]] {
        let router = router(&yahoo, &place, Some(feed(&url, &place, window)));
        for symbol in symbols {
            let (bars, ..) = load(&router, &place, symbol, Some(days_ago(50)), 0).await;
            assert!(bars.is_ok());
        }
    }
    let times: Vec<Instant> = seen.lock().unwrap().iter().map(|(at, _)| *at).collect();
    assert_eq!(times.len(), 8);
    for six in times.windows(6) {
        // The server sees a request after its place came, on a slow computer much later.
        let apart = six[5] - six[0];
        assert!(apart > Duration::from_millis(1_500), "{apart:?}");
    }
}

#[tokio::test]
async fn one_share_under_two_names_gets_the_name_that_was_asked_for() {
    let place = Place::new("names");
    let (url, seen) = server(massive).await;
    let feed = feed(&url, &place, QUICK);
    let range = (days_ago(200), days_ago(20));
    for name in ["BRK-B", "BRK.B", "NASDAQ:AAPL", "AAPL"] {
        let id = id(name);
        let found = feed
            .fetch_history(&id, "1d", range.0, range.1)
            .await
            .unwrap();
        assert!(found.bars.len() > 100, "{name}");
        let bars = found.bars.iter().map(|b| &b.instrument);
        let paid = found.dividends.iter().map(|d| &d.instrument);
        assert_eq!(found.dividends.len(), 1, "{name}");
        assert!(
            bars.chain(paid)
                .all(|named| named.to_string() == id.to_string()),
            "{name}"
        );
    }
    // Two shares, two requests each.
    assert_eq!(seen.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn a_split_replaces_the_whole_series_and_its_dividends() {
    let place = Place::new("split");
    let from = Some(days_ago(150));
    let (before, _) = server(|head| {
        let (status, mut answer) = massive(head);
        // Without its newest days, so that the next time has something to ask for.
        if let Some(rows) = answer["results"]
            .as_array_mut()
            .filter(|rows| rows.len() > 30)
        {
            rows.truncate(rows.len() - 3);
        }
        (status, answer)
    })
    .await;
    let old = router(GONE, &place, Some(feed(&before, &place, QUICK)));
    let (bars, ..) = load(&old, &place, "KO", from, 0).await;
    assert_eq!(closes(&bars.unwrap()), [dec!(200)]);

    // Four new shares for one: every price and every dividend is a quarter now.
    let (after, _) = server(|head| {
        let (status, mut answer) = massive(head);
        for row in answer["results"].as_array_mut().into_iter().flatten() {
            if row.get("c").is_some() {
                for (key, value) in [("o", 49.75), ("h", 50.375), ("l", 49.5625), ("c", 50.0)] {
                    row[key] = json!(value);
                }
            } else {
                row["split_adjusted_cash_amount"] = json!(0.375);
            }
        }
        (status, answer)
    })
    .await;
    let new = router(GONE, &place, Some(feed(&after, &place, QUICK)));
    let (bars, instead, _) = load(&new, &place, "KO", from, 0).await;
    let bars = bars.unwrap();
    assert_eq!(closes(&bars), [dec!(50)]);
    assert_eq!(instead.len(), 1);
    let vault = new.backup().unwrap().vault_of(&place.1, true);
    let saved = vault.read_bars(&id("KO"), D1, i64::MIN, i64::MAX).unwrap();
    assert_eq!(
        closes(&saved),
        [dec!(50)],
        "nothing in the old units is left"
    );
    let (paid, complete) = saved_dividends(vault, &id("KO"), D1, &bars).unwrap();
    assert!(complete);
    assert_eq!(paid.len(), 1);
    assert_eq!(paid[0].amount, dec!(0.375));
}

#[tokio::test]
async fn the_wait_is_told_only_when_something_is_asked_for() {
    let place = Place::new("wait");
    let yahoo = refusing().await;
    let (url, _) = server(massive).await;
    let range = (Some(days_ago(90)), Some(days_ago(30)));
    let quick = router(&yahoo, &place, Some(feed(&url, &place, QUICK)));
    let notes = Notes::default();
    let ko = id("KO");
    load_with_lead(&quick, &place.1, &ko, D1, range, 0, &notes)
        .await
        .unwrap();

    // Five requests just now, so another one has to wait. Written before each load, because a slow computer can
    // need seconds for one.
    let five_just_now = || {
        let now = chrono::Utc::now().timestamp_millis();
        let taken = json!([now, now, now, now, now]).to_string();
        std::fs::write(place.0.join("massive/requests.json"), taken).unwrap();
    };
    let busy = router(
        &yahoo,
        &place,
        Some(feed(&url, &place, Duration::from_secs(4))),
    );
    five_just_now();
    load_with_lead(&busy, &place.1, &ko, D1, range, 0, &notes)
        .await
        .unwrap();
    assert!(notes.said.lock().unwrap().is_empty(), "everything is saved");
    let pep = id("PEP");
    five_just_now();
    load_with_lead(&busy, &place.1, &pep, D1, range, 0, &notes)
        .await
        .unwrap();
    assert_eq!(*notes.said.lock().unwrap(), ["waits"]);
}

#[test]
fn the_usual_router_has_no_second_source() {
    // What orders, `run` and the MCP server use.
    assert!(KeylessRouter::new().unwrap().backup().is_none());
}

#[test]
fn the_key_is_not_in_debug_output() {
    let place = Place::new("debug");
    let shown = format!(
        "{:?}",
        router(GONE, &place, Some(feed(GONE, &place, QUICK)))
    );
    assert!(
        shown.contains("Secret(***)") && !shown.contains(KEY),
        "{shown}"
    );
}
