use super::*;
use rust_decimal::Decimal;
use std::sync::{Arc, Mutex};
use stockwise_engine::split_warmup;
use stockwise_types::{MarketEvent, Price, private_fs};
use stockwise_venues::{BinanceFeed, CoinbaseFeed, YahooFeed};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const DAY: i64 = 86_400;

/// A venue with one bar a day since 2015, today's included.
#[derive(Default)]
struct Venue {
    requests: Vec<String>,
    /// Answer only this many requests, then 404.
    serve: Option<usize>,
    /// Answer 429 this many times first.
    throttle: usize,
    /// Every price is divided by this and every volume multiplied, as after a split.
    split: i64,
    /// The oldest day of a dividend; it pays 8 every 100 days, adjusted for the split.
    dividends_from: Option<i64>,
    /// Today's session is over; otherwise it is still running.
    session_over: bool,
    /// A day listed without its close.
    no_close: Option<i64>,
    /// Yahoo's last price of today's session.
    session_price: Option<i64>,
    /// Days on which nothing traded, listed with the price of the day before and no volume.
    idle: Vec<i64>,
    /// The venue has no day of this range, both ends included.
    without: Option<(i64, i64)>,
    /// So many answers lack those days, and later ones have them. `None` for all.
    short_answers: Option<usize>,
    /// What later answers lack instead.
    then_without: Option<(i64, i64)>,
    /// Days with an open that is twice the high.
    odd: Vec<i64>,
    /// No day has a volume, as for a fund.
    no_volume: bool,
    /// Written behind every price.
    decimals: &'static str,
    /// A day with a price of 225000.
    dear: Option<i64>,
}

/// The day the tests started on, so that midnight in the middle of one changes nothing.
fn today() -> i64 {
    static TODAY: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *TODAY.get_or_init(|| now_ns() / DAY_NS)
}

fn answer(venue: &mut Venue, path: &str) -> (&'static str, String) {
    if venue.throttle > 0 {
        venue.throttle -= 1;
        return ("429 Too Many Requests", "{}".to_string());
    }
    if venue.serve.is_some_and(|n| venue.requests.len() >= n) {
        return ("404 Not Found", "{}".to_string());
    }
    venue.requests.push(path.to_string());
    if path.contains("NOSUCH") {
        let body = r#"{"chart":{"error":{"code":"Not Found"}}}"#;
        return ("404 Not Found", body.to_string());
    }
    let param = |name: &str| -> i64 {
        path.split(['?', '&'])
            .find_map(|p| p.strip_prefix(name)?.strip_prefix('='))
            .unwrap()
            .parse()
            .unwrap()
    };
    let idle = venue.idle.clone();
    let price = |day: i64| {
        let day = (0..=day).rev().find(|d| !idle.contains(d)).unwrap();
        1_000 * (1 + day % 7) / venue.split.max(1)
    };
    if path.starts_with("/api/v3/klines") {
        let (start, end) = (param("startTime") / 1_000, param("endTime") / 1_000);
        let rows: Vec<String> = (((start + DAY - 1) / DAY)..=(end / DAY).min(today()))
            .take(usize::try_from(param("limit")).unwrap())
            .map(|d| {
                let (p, open) = (price(d), d * DAY * 1_000);
                let close = open + DAY * 1_000 - 1;
                format!(r#"[{open},"{p}","{p}","{p}","{p}","1",{close}]"#)
            })
            .collect();
        return ("200 OK", format!("[{}]", rows.join(",")));
    }
    if path.starts_with("/products/") {
        let (start, end) = (param("start"), param("end"));
        assert!((end - start) / DAY < 300, "coinbase page too long");
        let rows: Vec<String> = (((start + DAY - 1) / DAY)..=(end / DAY).min(today()))
            .rev()
            .map(|d| {
                let p = price(d);
                format!("[{},{p},{p},{p},{p},1]", d * DAY)
            })
            .collect();
        return ("200 OK", format!("[{}]", rows.join(",")));
    }
    let (p1, p2) = (param("period1"), param("period2"));
    if venue.short_answers == Some(0) {
        venue.without = venue.then_without;
    }
    venue.short_answers = venue.short_answers.map(|n| n.saturating_sub(1));
    let days: Vec<i64> = ((p1 / DAY)..=today())
        .filter(|d| (p1..p2).contains(&(d * DAY)))
        .filter(|d| venue.without.is_none_or(|(a, b)| !(a..=b).contains(d)))
        .collect();
    let list = |f: &dyn Fn(i64) -> i64| {
        let v: Vec<String> = days.iter().map(|&d| f(d).to_string()).collect();
        v.join(",")
    };
    let text = |d: i64, price: i64| match venue.dear {
        Some(day) if day == d => "225000".to_string(),
        _ => format!("{price}{}", venue.decimals),
    };
    let list_prices = |f: &dyn Fn(i64) -> i64| {
        let v: Vec<String> = days.iter().map(|&d| text(d, f(d))).collect();
        v.join(",")
    };
    let opens = list_prices(&|d| price(d) * if venue.odd.contains(&d) { 2 } else { 1 });
    let wide = i64::from(venue.session_price.is_some());
    let highs = list_prices(&|d| price(d) + 50 * wide);
    let lows = list_prices(&|d| price(d) - 50 * wide);
    let closes: Vec<String> = days
        .iter()
        .map(|&d| match venue.no_close {
            Some(day) if day == d => "null".to_string(),
            _ => text(d, price(d)),
        })
        .collect();
    let closes = closes.join(",");
    let start = today() * DAY;
    let now = now_ns() / 1_000_000_000;
    let end = if venue.session_over {
        now - 1
    } else {
        now + DAY
    };
    let last = venue.session_price.map_or(String::new(), |p| {
        format!(r#""gmtoffset":0,"regularMarketTime":{end},"regularMarketPrice":{p},"#)
    });
    // Today's row carries the last trade time, not the session open.
    let stamp = |d: i64| if d == today() { p2 - 1 } else { d * DAY };
    let events: Vec<String> = venue
        .dividends_from
        .into_iter()
        .flat_map(|first| (first..today()).step_by(100))
        .filter(|d| (p1..p2).contains(&(d * DAY)))
        .map(|d| {
            let (date, amount) = (d * DAY, 8 / venue.split.max(1));
            format!(r#""{date}":{{"amount":{amount},"date":{date}}}"#)
        })
        .collect();
    let events = events.join(",");
    let body = format!(
        r#"{{"chart":{{"result":[{{"meta":{{{last}"currentTradingPeriod":{{"regular":{{"start":{start},"end":{end}}}}}}},"events":{{"dividends":{{{events}}}}},"timestamp":[{}],"indicators":{{"quote":[{{"open":[{opens}],"high":[{highs}],"low":[{lows}],"close":[{closes}],"volume":[{}]}}]}}}}]}}}}"#,
        list(&stamp),
        list(&|d| match idle.contains(&d) || venue.no_volume {
            true => 0,
            false => venue.split.max(1),
        }),
    );
    ("200 OK", body)
}

async fn stub() -> (Arc<Mutex<Venue>>, KeylessRouter) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let venue = Arc::new(Mutex::new(Venue::default()));
    let shared = venue.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let shared = shared.clone();
            tokio::spawn(async move {
                let mut buf = [0_u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let path = request.split_whitespace().nth(1).unwrap_or("");
                let (status, body) = answer(&mut shared.lock().unwrap(), path);
                let reply = format!(
                    "HTTP/1.1 {status}\r\nretry-after: 0\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(reply.as_bytes()).await;
            });
        }
    });
    (venue, router(&url))
}

fn router(url: &str) -> KeylessRouter {
    KeylessRouter::from_feeds(
        BinanceFeed::with_base_url(url).unwrap(),
        CoinbaseFeed::with_base_url(url).unwrap(),
        YahooFeed::with_base_url(url).unwrap(),
    )
}

struct TempVault(std::path::PathBuf, Vault);

impl TempVault {
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("stockwise-history-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        private_fs::create_dir_all(&dir).unwrap();
        let vault = Vault::open(&dir).unwrap();
        Self(dir, vault)
    }
}

impl Drop for TempVault {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn days_ago(n: i64) -> i64 {
    (today() - n) * DAY_NS
}

/// Day numbers of the saved bars, which must run without a hole up to yesterday.
fn assert_days(vault: &Vault, id: &InstrumentId, first_ago: i64) -> Vec<Bar> {
    let bars = vault
        .read_bars(id, SegmentKind::Bars1d, i64::MIN, i64::MAX)
        .unwrap();
    let days: Vec<i64> = bars.iter().map(|b| b.open_ts_ns / DAY_NS).collect();
    let expected: Vec<i64> = (today() - first_ago..today()).collect();
    assert_eq!(days, expected);
    bars
}

async fn run(router: &KeylessRouter, vault: &Vault, id: &InstrumentId, ago: i64) -> Result<Synced> {
    sync(
        router,
        vault,
        id,
        SegmentKind::Bars1d,
        days_ago(ago),
        now_ns(),
    )
    .await
}

#[tokio::test]
async fn pages_join_and_a_second_run_asks_only_for_the_tail() {
    let (venue, router) = stub().await;
    let v = TempVault::new("pages");
    let btc: InstrumentId = "COINBASE:BTC-USD".parse().unwrap();
    venue.lock().unwrap().throttle = 1;
    assert_eq!(run(&router, &v.1, &btc, 700).await.unwrap().new_bars, 700);
    // Today's candle was served and is not saved.
    assert_days(&v.1, &btc, 700);
    assert_eq!(venue.lock().unwrap().requests.len(), 3);

    venue.lock().unwrap().requests.clear();
    assert_eq!(
        run(&router, &v.1, &btc, 700).await.unwrap(),
        Synced::default()
    );
    assert_eq!(venue.lock().unwrap().requests.len(), 1);
}

#[tokio::test]
async fn one_range_request_pages_through_binance() {
    let (venue, router) = stub().await;
    let btc: InstrumentId = "BINANCE:BTCUSDT".parse().unwrap();
    let bars = router
        .fetch_bars_between(&btc, "1d", days_ago(2_500), now_ns())
        .await
        .unwrap();
    let days: Vec<i64> = bars.iter().map(|b| b.open_ts_ns / DAY_NS).collect();
    assert_eq!(days, (today() - 2_500..today()).collect::<Vec<_>>());
    assert_eq!(venue.lock().unwrap().requests.len(), 3);
}

#[tokio::test]
async fn interrupted_downloads_resume_without_holes() {
    let (venue, router) = stub().await;
    let v = TempVault::new("resume");
    let btc: InstrumentId = "COINBASE:BTC-USD".parse().unwrap();
    run(&router, &v.1, &btc, 50).await.unwrap();
    // An earlier start is added in front, and dies after one page.
    venue.lock().unwrap().requests.clear();
    venue.lock().unwrap().serve = Some(1);
    assert!(run(&router, &v.1, &btc, 700).await.is_err());

    venue.lock().unwrap().requests.clear();
    venue.lock().unwrap().serve = None;
    run(&router, &v.1, &btc, 700).await.unwrap();
    assert_days(&v.1, &btc, 700);
    // The first page is not asked for again: two for the rest of the head, one for the tail.
    assert_eq!(venue.lock().unwrap().requests.len(), 3);
}

#[tokio::test]
async fn a_running_session_is_not_saved_and_a_split_replaces_the_series() {
    let (venue, router) = stub().await;
    let v = TempVault::new("split");
    let aapl: InstrumentId = "AAPL".parse().unwrap();
    run(&router, &v.1, &aapl, 400).await.unwrap();
    let before = assert_days(&v.1, &aapl, 400);

    // A download that dies part way leaves the old prices alone.
    venue.lock().unwrap().split = 4;
    venue.lock().unwrap().requests.clear();
    venue.lock().unwrap().serve = Some(2);
    assert!(run(&router, &v.1, &aapl, 400).await.is_err());
    assert_eq!(assert_days(&v.1, &aapl, 400), before);
    venue.lock().unwrap().serve = None;
    let report = run(&router, &v.1, &aapl, 400).await.unwrap();
    assert!(report.redownloaded);
    let after = assert_days(&v.1, &aapl, 400);
    for (old, new) in before.iter().zip(&after) {
        assert_eq!(
            old.close.as_decimal() / dec!(4),
            new.close.as_decimal(),
            "every bar is rescaled, not only the tail"
        );
        assert_eq!(old.volume * dec!(4), new.volume, "and so is its volume");
    }
}

#[tokio::test]
async fn a_symbol_that_is_another_share_now_does_not_continue_the_saved_prices() {
    let (halted, reused) = ((today() - 299, today() - 51), (0, today() - 51));
    for (tag, without, first_ago) in [("halted", halted, 400), ("reused", reused, 50)] {
        let (venue, router) = stub().await;
        let v = TempVault::new(tag);
        let id: InstrumentId = "ACME.NS".parse().unwrap();
        let day = SegmentKind::Bars1d;
        sync(&router, &v.1, &id, day, days_ago(400), days_ago(300))
            .await
            .unwrap();
        venue.lock().unwrap().without = Some(without);
        let synced = run(&router, &v.1, &id, 400).await.unwrap();
        assert_eq!(synced.redownloaded, tag == "reused");
        let (from, to) = (Some(days_ago(400)), Some(now_ns()));
        let bars = load_bars(&router, &v.1, &id, day, from, to).await.unwrap();
        assert_eq!(bars[0].open_ts_ns / DAY_NS, today() - first_ago, "{tag}");
        assert_eq!(bars.len(), if tag == "reused" { 50 } else { 151 }, "{tag}");
        // Moved, not deleted, and only once.
        run(&router, &v.1, &id, 400).await.unwrap();
        let aside = std::fs::read_dir(v.0.join("set-aside")).map_or(0, Iterator::count);
        assert_eq!(aside, usize::from(tag == "reused"));
    }
}

/// The months without a price were asked for already, so they count as loaded, and the last saved day lies far
/// before what is asked for now.
#[tokio::test]
async fn another_share_is_noticed_after_empty_months_that_were_loaded() {
    let day = SegmentKind::Bars1d;
    for (tag, before, bars) in [("halted-long", today() - 299, 151), ("reused-long", 0, 50)] {
        let (venue, router) = stub().await;
        let v = TempVault::new(tag);
        let id: InstrumentId = "ACME.NS".parse().unwrap();
        sync(&router, &v.1, &id, day, days_ago(400), days_ago(300))
            .await
            .unwrap();
        venue.lock().unwrap().without = Some((today() - 299, today() - 51));
        sync(&router, &v.1, &id, day, days_ago(400), days_ago(100))
            .await
            .unwrap();
        venue.lock().unwrap().without = Some((before, today() - 51));
        run(&router, &v.1, &id, 400).await.unwrap();
        let saved = v.1.read_bars(&id, day, i64::MIN, i64::MAX).unwrap();
        assert_eq!(saved.len(), bars, "{tag}");
        let aside = v.0.join("set-aside");
        assert_eq!(aside.exists(), tag == "reused-long");

        // Another program came to the same answer a moment later. It must not move what is new.
        assert_eq!(
            v.1.set_aside_listing(&id, days_ago(300)).unwrap().is_some(),
            bars == 151
        );
    }
}

/// The second answer has nothing at all, or begins in the middle. That proves neither a halt nor another share.
#[tokio::test]
async fn a_second_answer_that_proves_nothing_keeps_the_saved_prices() {
    let day = SegmentKind::Bars1d;
    for (tag, lacks) in [("empty", (0, today())), ("middle", (0, today() - 200))] {
        let (venue, router) = stub().await;
        let v = TempVault::new(&format!("second-{tag}"));
        let id: InstrumentId = "ACME.NS".parse().unwrap();
        sync(&router, &v.1, &id, day, days_ago(400), days_ago(300))
            .await
            .unwrap();
        venue.lock().unwrap().without = Some((today() - 299, today() - 51));
        sync(&router, &v.1, &id, day, days_ago(400), days_ago(100))
            .await
            .unwrap();
        let saved = || v.1.read_bars(&id, day, i64::MIN, i64::MAX).unwrap();
        let before = saved();
        assert_eq!(before.len(), 101);
        {
            let mut venue = venue.lock().unwrap();
            venue.short_answers = Some(1);
            venue.then_without = Some(lacks);
        }
        let error = run(&router, &v.1, &id, 400).await.unwrap_err();
        assert!(
            error.to_string().contains("do not fit together"),
            "{tag}: {error:#}"
        );
        assert_eq!(saved(), before, "{tag}");
        assert!(!v.0.join("set-aside").exists(), "{tag}");
    }
}

#[tokio::test]
async fn one_short_answer_does_not_cost_the_saved_prices() {
    let (venue, router) = stub().await;
    let v = TempVault::new("short");
    let id: InstrumentId = "ACME.NS".parse().unwrap();
    let day = SegmentKind::Bars1d;
    sync(&router, &v.1, &id, day, days_ago(400), days_ago(300))
        .await
        .unwrap();
    let saved = || v.1.read_bars(&id, day, i64::MIN, i64::MAX).unwrap();
    let before = saved();
    {
        let mut venue = venue.lock().unwrap();
        venue.without = Some((0, today() - 51));
        venue.short_answers = Some(1);
    }
    let error = run(&router, &v.1, &id, 400).await.unwrap_err();
    assert!(
        error.to_string().contains("do not fit together"),
        "{error:#}"
    );
    assert_eq!(saved(), before);
    assert!(!v.0.join("set-aside").exists());
    // Nothing counts as loaded that is not there, so the next try fills it.
    run(&router, &v.1, &id, 400).await.unwrap();
    assert_days(&v.1, &id, 400);

    // While the feed is in doubt, a test still runs on what is saved.
    let v = TempVault::new("short-test");
    sync(&router, &v.1, &id, day, days_ago(400), days_ago(300))
        .await
        .unwrap();
    {
        let mut venue = venue.lock().unwrap();
        venue.without = Some((0, today() - 51));
        venue.short_answers = Some(1);
    }
    let (from, to) = (Some(days_ago(400)), Some(now_ns()));
    let bars = load_bars(&router, &v.1, &id, day, from, to).await.unwrap();
    assert_eq!(bars, before);
}

#[tokio::test]
async fn todays_session_is_saved_once_it_ends_under_its_open_time() {
    let (venue, router) = stub().await;
    let v = TempVault::new("session");
    let aapl: InstrumentId = "AAPL".parse().unwrap();
    run(&router, &v.1, &aapl, 10).await.unwrap();
    assert_days(&v.1, &aapl, 10);

    venue.lock().unwrap().session_over = true;
    assert_eq!(run(&router, &v.1, &aapl, 10).await.unwrap().new_bars, 1);
    run(&router, &v.1, &aapl, 10).await.unwrap();
    let bars =
        v.1.read_bars(&aapl, SegmentKind::Bars1d, i64::MIN, i64::MAX)
            .unwrap();
    assert_eq!(bars.len(), 11);
    assert_eq!(bars[10].open_ts_ns, today() * DAY_NS);
}

#[tokio::test]
async fn a_day_listed_without_its_close_is_asked_for_again() {
    let (venue, router) = stub().await;
    let v = TempVault::new("no-close");
    let ko: InstrumentId = "KO".parse().unwrap();
    let weekday = |d: &i64| (d + 3) % 7 < 5;
    let day = (today() - 6..=today() - 2).rev().find(weekday).unwrap();
    venue.lock().unwrap().no_close = Some(day);
    // The next day's close is there both times, this one's is not.
    for _ in 0..2 {
        run(&router, &v.1, &ko, 30).await.unwrap();
        let bars =
            v.1.read_bars(&ko, SegmentKind::Bars1d, i64::MIN, i64::MAX)
                .unwrap();
        assert_eq!(bars.len(), 29);
        assert!(bars.iter().all(|b| b.open_ts_ns / DAY_NS != day));
    }
    venue.lock().unwrap().no_close = None;
    // Also when the range ends on that day, as with `backtest --to`, though a later day is saved.
    let to = (day + 1) * DAY_NS - 1;
    let synced = sync(&router, &v.1, &ko, SegmentKind::Bars1d, days_ago(30), to).await;
    assert_eq!(synced.unwrap().new_bars, 1);
    assert_days(&v.1, &ko, 30);
}

#[tokio::test]
async fn a_day_without_an_official_close_is_used_but_not_saved_until_it_has_one() {
    let (venue, router) = stub().await;
    let v = TempVault::new("unofficial");
    let ko: InstrumentId = "KO".parse().unwrap();
    let kind = SegmentKind::Bars1d;
    let official = 1_000 * (1 + today() % 7);
    let set = |no_close| {
        let mut venue = venue.lock().unwrap();
        venue.requests.clear();
        venue.session_over = true;
        venue.no_close = no_close;
        venue.session_price = Some(official + 20);
    };
    // As with `backtest --from .. --to` today.
    let load = async || {
        let (from, to) = (Some(days_ago(30)), Some(days_ago(-1) - 1));
        load_from(None, &router, &v.1, &ko, kind, from, to, 0)
            .await
            .unwrap()
    };
    let close = |bars: &[Bar]| bars.last().unwrap().close.as_decimal();

    set(Some(today()));
    for _ in 0..2 {
        venue.lock().unwrap().requests.clear();
        let (bars, unofficial) = load().await;
        assert_eq!((bars.len(), close(&bars)), (31, (official + 20).into()));
        assert_eq!(unofficial.as_ref(), bars.last());
        assert_eq!(venue.lock().unwrap().requests.len(), 1, "asked again");
        assert_days(&v.1, &ko, 30);
        let (_, complete) = history::saved_dividends(&v.1, &ko, kind, &bars).unwrap();
        assert!(complete);
    }

    // The official close is 2% to 0.3% away, and that is no split.
    set(None);
    let synced = run(&router, &v.1, &ko, 30).await.unwrap();
    assert_eq!((synced.new_bars, synced.redownloaded), (1, false));
    assert_eq!(synced.unofficial, None);
    let (bars, unofficial) = load().await;
    assert_eq!((bars.len(), close(&bars)), (31, official.into()));
    assert_eq!(unofficial, None);

    // Yahoo can withdraw it for a while; the saved one stays.
    set(Some(today()));
    let (bars, unofficial) = load().await;
    assert_eq!((bars.len(), close(&bars)), (31, official.into()));
    assert_eq!(unofficial, None);
}

#[tokio::test]
async fn a_close_that_is_not_official_is_tested_once_and_never_warms_up() {
    let (venue, router) = stub().await;
    {
        let mut venue = venue.lock().unwrap();
        venue.session_over = true;
        venue.no_close = Some(today());
        venue.session_price = Some(1_000 * (1 + today() % 7));
    }
    let v = TempVault::new("unofficial-lead");
    let ko: InstrumentId = "KO".parse().unwrap();
    let kind = SegmentKind::Bars1d;
    let from = days_ago(10);
    // The second time, everything but today is saved.
    for _ in 0..2 {
        let lead = 20 * DAY_NS;
        let loaded = load_from(None, &router, &v.1, &ko, kind, Some(from), None, lead).await;
        let (bars, unofficial) = loaded.unwrap();
        let last = unofficial.unwrap();
        assert_eq!((bars.len(), bars.last()), (31, Some(&last)));
        let events: Vec<_> = bars.into_iter().map(MarketEvent::Bar).collect();
        let (earlier, tested) = split_warmup(events, Some(from), 5);
        assert_eq!((earlier.len(), tested.len()), (20, 11));
        let last = MarketEvent::Bar(last);
        assert_eq!(tested.iter().filter(|e| **e == last).count(), 1);
        assert!(!earlier.contains(&last));
        assert_days(&v.1, &ko, 30);
    }
}

#[tokio::test]
async fn a_failed_download_before_the_test_does_not_stop_it() {
    let (venue, router) = stub().await;
    let v = TempVault::new("no-lead");
    let ko: InstrumentId = "KO".parse().unwrap();
    let from = days_ago(20);
    // The days asked for are one request. Everything after it fails.
    venue.lock().unwrap().serve = Some(1);
    let kind = SegmentKind::Bars1d;
    let lead = 300 * DAY_NS;
    let (bars, _) = load_from(None, &router, &v.1, &ko, kind, Some(from), None, lead)
        .await
        .unwrap();
    assert_eq!(bars.first().unwrap().open_ts_ns / DAY_NS, from / DAY_NS);
    assert!(bars.len() >= 20, "{}", bars.len());
}

/// The bars that get a strategy ready come in pages, oldest first, and a later page can fail.
#[tokio::test]
async fn a_strategy_does_not_get_ready_on_bars_that_stop_long_before_the_test() {
    // The first answer has the days asked for, the next two the bars before them.
    for (answers, ready) in [(1, 0), (2, 0), (3, 250)] {
        let (venue, router) = stub().await;
        let v = TempVault::new(&format!("lead-hole-{answers}"));
        let ko: InstrumentId = "KO".parse().unwrap();
        let from = days_ago(20);
        let kind = SegmentKind::Bars1d;
        let lead = history::warmup_lead_ns(stockwise_engine::lead_bars(30), kind);
        venue.lock().unwrap().serve = Some(answers);
        // The second time, what was downloaded before the failure is saved.
        for _ in 0..2 {
            let loaded = load_from(None, &router, &v.1, &ko, kind, Some(from), None, lead).await;
            let events: Vec<_> = loaded
                .unwrap()
                .0
                .into_iter()
                .map(MarketEvent::Bar)
                .collect();
            let (earlier, tested) = split_warmup(events, Some(from), 30);
            assert_eq!(earlier.len(), ready, "{answers} answers");
            assert_eq!(tested[0].ts_ns() / DAY_NS, from / DAY_NS);
            let cold = stockwise_engine::cold_symbols(&earlier, &tested, 30);
            assert_eq!(cold.is_empty(), ready > 0, "{answers} answers");
        }
    }
}

#[tokio::test]
async fn a_day_without_an_official_close_is_kept_when_a_page_ends_on_it() {
    let (venue, router) = stub().await;
    {
        let mut venue = venue.lock().unwrap();
        venue.session_over = true;
        venue.no_close = Some(today());
        venue.session_price = Some(1_000 * (1 + today() % 7));
    }
    let ko: InstrumentId = "KO".parse().unwrap();
    let kind = SegmentKind::Bars1d;
    // The page after the one that ends on today's bar has no bar at all.
    for saved_until in 290..=302 {
        let v = TempVault::new(&format!("page-edge-{saved_until}"));
        let (from, saved) = (days_ago(400), days_ago(saved_until));
        sync(&router, &v.1, &ko, kind, from, saved).await.unwrap();
        let (_, unofficial) = load_from(None, &router, &v.1, &ko, kind, Some(from), None, 0)
            .await
            .unwrap();
        assert!(unofficial.is_some(), "saved until {saved_until} days ago");
    }
}

#[tokio::test]
async fn an_index_that_is_left_out_is_not_named_as_unofficial() {
    let (venue, router) = stub().await;
    {
        let mut venue = venue.lock().unwrap();
        venue.session_over = true;
        venue.no_close = Some(today());
        venue.session_price = Some(1_000 * (1 + today() % 7));
    }
    let v = TempVault::new("index-left-out");
    let aapl: InstrumentId = "AAPL".parse().unwrap();
    let kind = SegmentKind::Bars1d;
    let (bars, _) = load_from(
        None,
        &router,
        &v.1,
        &aapl,
        kind,
        Some(days_ago(30)),
        None,
        0,
    )
    .await
    .unwrap();
    // With shares that go on for a month longer, the index does not cover the backtest.
    for (days_longer, named) in [(0, 1), (30, 0)] {
        let mut events: Vec<_> = bars.iter().cloned().map(MarketEvent::Bar).collect();
        let mut later = bars.last().unwrap().clone();
        later.open_ts_ns += days_longer * DAY_NS;
        later.close_ts_ns += days_longer * DAY_NS;
        events.push(MarketEvent::Bar(later));
        let mut unofficial = Vec::new();
        let ids = std::slice::from_ref(&aapl);
        crate::cli::report::index_bars(&router, &v.1, ids, kind, &events, false, &mut unofficial)
            .await
            .unwrap();
        assert_eq!(unofficial.len(), named, "{days_longer}");
    }
}

#[tokio::test]
async fn a_stale_vault_is_topped_up_and_works_offline() {
    let (_venue, router) = stub().await;
    let v = TempVault::new("offline");
    let aapl: InstrumentId = "AAPL".parse().unwrap();
    let kind = SegmentKind::Bars1d;
    sync(&router, &v.1, &aapl, kind, days_ago(30), days_ago(10))
        .await
        .unwrap();
    // A bar saved mid-session under the trade time gives way to the finished one.
    let mut odd = v.1.read_bars(&aapl, kind, i64::MIN, i64::MAX).unwrap()[5].clone();
    odd.open_ts_ns += 3_600_000_000_000;
    odd.close = Price::try_new(odd.close.as_decimal()).unwrap();
    v.1.write_bars(&aapl, kind, &[odd]).unwrap();

    let bars = load_bars(&router, &v.1, &aapl, kind, None, None)
        .await
        .unwrap();
    assert_eq!(bars.len(), 30);
    assert_days(&v.1, &aapl, 30);

    let closed = router_to_nowhere();
    let offline = load_bars(&closed, &v.1, &aapl, kind, None, None)
        .await
        .unwrap();
    assert_eq!(offline, bars);
    let msft: InstrumentId = "MSFT".parse().unwrap();
    assert!(
        load_bars(&closed, &v.1, &msft, kind, None, None)
            .await
            .is_err()
    );
}

/// Days ago and amount of every saved dividend, and whether they cover the saved bars.
fn dividends(vault: &Vault, id: &InstrumentId) -> (Vec<(i64, rust_decimal::Decimal)>, bool) {
    let kind = SegmentKind::Bars1d;
    let bars = vault.read_bars(id, kind, i64::MIN, i64::MAX).unwrap();
    let (saved, complete) = history::saved_dividends(vault, id, kind, &bars).unwrap();
    let rows = saved.iter().map(|d| (today() - d.ex_ns / DAY_NS, d.amount));
    (rows.collect(), complete)
}

#[tokio::test]
async fn dividends_come_with_the_bars_and_follow_a_split() {
    let (venue, router) = stub().await;
    let v = TempVault::new("dividends");
    let ko: InstrumentId = "KO".parse().unwrap();
    venue.lock().unwrap().dividends_from = Some(today() - 650);
    // The first run dies after one of its three pages; the next one goes on from there.
    venue.lock().unwrap().serve = Some(1);
    assert!(run(&router, &v.1, &ko, 700).await.is_err());
    venue.lock().unwrap().serve = None;
    run(&router, &v.1, &ko, 700).await.unwrap();
    let all = |amount| [650, 550, 450, 350, 250, 150, 50].map(|ago| (ago, amount));
    assert_eq!(dividends(&v.1, &ko), (all(dec!(8)).to_vec(), true));

    venue.lock().unwrap().split = 4;
    assert!(run(&router, &v.1, &ko, 700).await.unwrap().redownloaded);
    assert_eq!(dividends(&v.1, &ko), (all(dec!(2)).to_vec(), true));
}

#[tokio::test]
async fn minute_history_older_than_the_venue_costs_few_requests() {
    let (venue, router) = stub().await;
    let v = TempVault::new("old-minutes");
    let ko: InstrumentId = "KO".parse().unwrap();
    venue.lock().unwrap().dividends_from = Some(today() - 350);
    let kind = SegmentKind::Bars1m;
    sync(&router, &v.1, &ko, kind, days_ago(400), now_ns())
        .await
        .unwrap();
    // Two for the dividends of the older year, then one or two a day for the last 29 days.
    let asked = venue.lock().unwrap().requests.len();
    assert!(asked < 40, "{asked} requests");
    let saved = v.1.dividends(&ko, kind, i64::MIN, i64::MAX).unwrap();
    let ago: Vec<i64> = saved.iter().map(|d| today() - d.ex_ns / DAY_NS).collect();
    assert_eq!(ago, [350, 250, 150, 50]);
}

#[tokio::test]
async fn a_vault_without_dividends_fetches_them_and_notices_an_old_split() {
    let (venue, router) = stub().await;
    let kind = SegmentKind::Bars1d;
    for split in [1, 4] {
        let v = TempVault::new(&format!("no-dividends-{split}"));
        let ko: InstrumentId = "KO".parse().unwrap();
        // What an older version left: bars and their coverage only.
        venue.lock().unwrap().split = 1;
        let bars = router
            .fetch_bars_between(&ko, "1d", days_ago(400), now_ns())
            .await
            .unwrap();
        v.1.write_bars(&ko, kind, &bars).unwrap();
        v.1.add_coverage(&ko, kind, days_ago(400), days_ago(1))
            .unwrap();
        assert_eq!(dividends(&v.1, &ko), (Vec::new(), false));

        venue.lock().unwrap().split = split;
        venue.lock().unwrap().dividends_from = Some(today() - 350);
        let bars = load_bars(&router, &v.1, &ko, kind, None, None)
            .await
            .unwrap();
        assert_eq!(bars.len(), 400);
        let amount = dec!(8) / rust_decimal::Decimal::from(split);
        let want = [350, 250, 150, 50].map(|ago| (ago, amount));
        assert_eq!(dividends(&v.1, &ko), (want.to_vec(), true));
        let highest = bars.iter().map(|b| b.close.as_decimal()).max().unwrap();
        assert_eq!(
            highest,
            dec!(875) * amount,
            "the bars are in the same units"
        );
    }
}

#[tokio::test]
async fn old_minute_bars_get_dividends_only_in_their_own_units() {
    let (venue, router) = stub().await;
    let kind = SegmentKind::Bars1m;
    let ko: InstrumentId = "KO".parse().unwrap();
    venue.lock().unwrap().dividends_from = Some(today() - 55);
    let daily = router
        .fetch_bars_between(&ko, "1d", days_ago(60), days_ago(40))
        .await
        .unwrap();
    // One minute a day, all older than the minutes Yahoo still has.
    let minute = |b: &Bar| Bar {
        close_ts_ns: b.open_ts_ns + 60_000_000_000,
        ..b.clone()
    };
    let bars: Vec<Bar> = daily.iter().map(minute).collect();
    for (split, fits) in [(1, true), (4, false)] {
        let v = TempVault::new(&format!("minute-units-{split}"));
        v.1.write_bars(&ko, kind, &bars).unwrap();
        v.1.add_coverage(&ko, kind, days_ago(60), days_ago(39))
            .unwrap();
        venue.lock().unwrap().split = split;
        sync(&router, &v.1, &ko, kind, days_ago(60), now_ns())
            .await
            .unwrap();
        let (paid, complete) = history::saved_dividends(&v.1, &ko, kind, &bars).unwrap();
        let paid: Vec<_> = paid
            .iter()
            .map(|d| (today() - d.ex_ns / DAY_NS, d.amount))
            .collect();
        let want = if fits { vec![(55, dec!(8))] } else { vec![] };
        assert_eq!((paid, complete), (want, fits), "split {split}");
        let kept = v.1.read_bars(&ko, kind, i64::MIN, days_ago(39)).unwrap();
        assert_eq!(kept, bars, "minutes Yahoo no longer has are kept");
    }
}

#[tokio::test]
async fn a_list_is_downloaded_past_a_name_that_the_venue_does_not_have() {
    let (venue, router) = stub().await;
    let v = TempVault::new("list");
    let path = v.0.join("us.txt");
    std::fs::write(&path, "KO\nNOSUCH\n\nPEP, NOSUCH2\n").unwrap();
    let file = SymbolFile::read(&path).unwrap();
    let from = Some(day_of(days_ago(20)).to_string());
    let pull = async |router: &KeylessRouter| {
        let format = OutputFormat::Json;
        let pulled = pull_file(router, &v.1, &file, "1d", from.as_deref(), None, format).await;
        pulled.unwrap_err()
    };
    let err = pull(&router).await;
    let why = format!("{err:#}");
    assert!(
        why.starts_with("2 of 4 symbols were not downloaded: line 2 of `us.txt`: AUTO:NOSUCH: "),
        "{why}"
    );
    assert!(crate::cli::error::json_error(&err).contains("not_found"));
    for symbol in ["KO", "PEP"] {
        let id = symbol.parse().unwrap();
        let bars = v.1.read_bars(&id, SegmentKind::Bars1d, i64::MIN, i64::MAX);
        assert!(bars.unwrap().len() > 10, "{symbol}");
    }

    // When the venue wants a pause, the other names are not asked for.
    let asked = venue.lock().unwrap().requests.len();
    venue.lock().unwrap().throttle = 1_000;
    let why = format!("{:#}", pull(&router).await);
    assert!(why.starts_with("4 of 4 symbols"), "{why}");
    assert_eq!(venue.lock().unwrap().requests.len(), asked);
    assert!(venue.lock().unwrap().throttle > 980);
}

#[test]
fn a_long_load_says_how_far_it_is() {
    let id = |symbol: &str| symbol.parse::<InstrumentId>().unwrap();
    let seconds = Duration::from_secs;

    // Without a terminal: whole lines, and none while it is quick.
    let mut loading = Loading::on("prices", 50, false);
    let mut lines = Vec::new();
    for second in 0..50 {
        let (place, line) = loading.step(&id("INFY.NS"), seconds(second));
        assert_eq!(place, None);
        lines.extend(line);
    }
    assert_eq!(
        lines,
        [
            "loading prices: 5 of 50 symbols are ready",
            "loading prices: 15 of 50 symbols are ready",
            "loading prices: 25 of 50 symbols are ready",
            "loading prices: 35 of 50 symbols are ready",
            "loading prices: 45 of 50 symbols are ready",
        ]
    );

    // On a terminal: the place of each symbol, on a line that is replaced.
    let mut loading = Loading::on("prices", 2, true);
    for (symbol, place) in [
        ("INFY.NS", "1 of 2: INFY.NS"),
        ("NSE:TCS", "2 of 2: NSE:TCS"),
    ] {
        let step = loading.step(&id(symbol), seconds(60));
        assert_eq!(step, (Some(place.to_string()), None));
    }
    // One symbol needs no count.
    for terminal in [false, true] {
        let step = Loading::on("prices", 1, terminal).step(&id("AAPL"), seconds(60));
        assert_eq!(step, (None, None));
    }
}

#[test]
fn a_download_keeps_the_place_of_its_symbol_on_the_line() {
    let id = "INFY.NS".parse().unwrap();
    let line = |place| downloading_text(place, &id, "1d", 1_704_067_200_000_000_000);
    assert_eq!(
        line(None),
        "AUTO:INFY.NS: downloading 1d bars from 2024-01-01"
    );
    assert_eq!(
        line(Some("3 of 50: INFY.NS")),
        "3 of 50: INFY.NS: downloading 1d bars from 2024-01-01"
    );
}

fn router_to_nowhere() -> KeylessRouter {
    router("http://127.0.0.1:1")
}

#[test]
fn the_same_odd_day_is_told_once_however_often_the_bars_are_loaded() {
    let told = Mutex::default();
    let id: InstrumentId = "VOD.L".parse().unwrap();
    let odd = |day: i64| OddBar::new(day * DAY_NS, (day + 1) * DAY_NS - 1, 0, true);
    assert_eq!(news(&id, &[odd(1)], &told).len(), 1);
    assert!(news(&id, &[odd(1)], &told).is_empty());
    let more = news(&id, &[odd(1), odd(2)], &told);
    assert!(
        more.len() == 1 && more[0].contains("1970-01-03"),
        "{more:?}"
    );
}

/// The file of the month `ago` days back.
fn month_file(v: &TempVault, id: &InstrumentId, kind: SegmentKind, ago: i64) -> std::path::PathBuf {
    let month = day_of(days_ago(ago))[..7].to_string();
    let segments = v.1.list_segments(Some(id)).unwrap();
    let found = segments
        .iter()
        .find(|s| s.kind == kind && s.period == month)
        .unwrap();
    v.0.join(&found.rel_path)
}

/// Contents of the files that were moved out of the way.
fn set_aside(v: &TempVault) -> Vec<Vec<u8>> {
    let Ok(entries) = std::fs::read_dir(v.0.join("set-aside")) else {
        return Vec::new();
    };
    entries
        .map(|e| std::fs::read(e.unwrap().path()).unwrap())
        .collect()
}

#[tokio::test]
async fn a_damaged_or_deleted_month_is_downloaded_again() {
    for (tag, damage) in [("bits", Some(true)), ("cut", Some(false)), ("gone", None)] {
        let (venue, router) = stub().await;
        let v = TempVault::new(&format!("damaged-{tag}"));
        let ko: InstrumentId = "KO".parse().unwrap();
        let kind = SegmentKind::Bars1d;
        run(&router, &v.1, &ko, 200).await.unwrap();
        let whole = assert_days(&v.1, &ko, 200);
        let file = month_file(&v, &ko, kind, 100);
        let mut bytes = std::fs::read(&file).unwrap();
        match damage {
            Some(true) => bytes[60] ^= 4,
            Some(false) => bytes.truncate(50),
            None => {}
        }
        std::fs::write(&file, &bytes).unwrap();
        if damage.is_none() {
            std::fs::remove_file(&file).unwrap();
        }

        // Without the internet nothing is touched, and no test runs across the hole.
        let nowhere = router_to_nowhere();
        let err = load_bars(&nowhere, &v.1, &ko, kind, None, None)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("damaged"), "{tag}: {err:#}");
        assert_eq!(file.exists(), damage.is_some(), "{tag}");
        // Days that need nothing from that month are not affected.
        let recent = load_bars(&nowhere, &v.1, &ko, kind, Some(days_ago(20)), None).await;
        assert_eq!(recent.unwrap().len(), 20, "{tag}");

        venue.lock().unwrap().requests.clear();
        let bars = load_bars(&router, &v.1, &ko, kind, None, None)
            .await
            .unwrap();
        assert_eq!(bars, whole, "{tag}");
        // One for the month, one for the newest days.
        assert_eq!(venue.lock().unwrap().requests.len(), 2, "{tag}");
        assert!(v.1.verify_all(None).unwrap().iter().all(|r| r.ok), "{tag}");
        let kept = damage.map(|_| bytes);
        assert_eq!(set_aside(&v), Vec::from_iter(kept), "{tag}");
    }
}

/// The same month is damaged in both: the downloaded one comes back, the user's own one must not be
/// filled with downloaded prices.
#[tokio::test]
async fn a_repair_leaves_damaged_own_prices_alone() {
    let (venue, router) = stub().await;
    let v = TempVault::new("damaged-own");
    let ko: InstrumentId = "KO".parse().unwrap();
    let kind = SegmentKind::Bars1d;
    run(&router, &v.1, &ko, 200).await.unwrap();
    let whole = assert_days(&v.1, &ko, 200);
    let own = stockwise_vault::OwnPrices::open(&v.0).unwrap();
    own.replace(&ko, kind, &whole, true).unwrap();
    let theirs = month_file(&v, &ko, kind, 100);
    let mine = v.0.join("own").join(theirs.strip_prefix(&v.0).unwrap());
    assert!(mine.exists());
    for file in [&theirs, &mine] {
        std::fs::write(file, b"half a file").unwrap();
    }

    let bars = load_bars(&router, &v.1, &ko, kind, None, None)
        .await
        .unwrap();
    assert_eq!(bars, whole);
    assert_eq!(set_aside(&v), [b"half a file"]);

    venue.lock().unwrap().requests.clear();
    let own_bars =
        |from| crate::cli::own::load_bars(&v.0, &ko, kind, from, None, 0).map(|(bars, _)| bars);
    let err = format!("{:#}", own_bars(None).unwrap_err());
    assert!(err.contains("--replace"), "{err}");
    assert_eq!(own_bars(Some(days_ago(20))).unwrap().len(), 20);
    assert_eq!(std::fs::read(&mine).unwrap(), b"half a file");
    assert!(!v.0.join("own/set-aside").exists());
    assert!(venue.lock().unwrap().requests.is_empty());
}

#[tokio::test]
async fn a_damaged_first_month_does_not_move_the_start() {
    let (_venue, router) = stub().await;
    let v = TempVault::new("damaged-first");
    let ko: InstrumentId = "KO".parse().unwrap();
    let kind = SegmentKind::Bars1d;
    run(&router, &v.1, &ko, 200).await.unwrap();
    std::fs::write(month_file(&v, &ko, kind, 200), b"SWV1").unwrap();
    let bars = load_bars(&router, &v.1, &ko, kind, None, None)
        .await
        .unwrap();
    assert_eq!(bars.len(), 200);
    assert_days(&v.1, &ko, 200);
}

#[tokio::test]
async fn damaged_minutes_the_venue_no_longer_has_are_kept_aside() {
    let (_venue, router) = stub().await;
    let v = TempVault::new("damaged-minutes");
    let kind = SegmentKind::Bars1m;
    let ko: InstrumentId = "KO".parse().unwrap();
    let daily = router
        .fetch_bars_between(&ko, "1d", days_ago(200), days_ago(100))
        .await
        .unwrap();
    v.1.write_bars(&ko, kind, &daily).unwrap();
    v.1.add_coverage(&ko, kind, days_ago(200), days_ago(100))
        .unwrap();
    let file = month_file(&v, &ko, kind, 150);
    std::fs::write(&file, b"half a file").unwrap();
    for _ in 0..2 {
        sync(&router, &v.1, &ko, kind, days_ago(200), now_ns())
            .await
            .unwrap();
        assert_eq!(set_aside(&v), [b"half a file"]);
        assert!(!file.exists());
    }
    let left = v.1.read_bars(&ko, kind, i64::MIN, days_ago(100)).unwrap();
    let month = day_of(days_ago(150))[..7].to_string();
    let lost = |b: &&Bar| day_of(b.open_ts_ns).starts_with(&month);
    assert_eq!(left.len(), daily.iter().filter(|b| !lost(b)).count());
}

#[tokio::test]
async fn a_split_does_not_delete_a_damaged_file() {
    let (venue, router) = stub().await;
    let v = TempVault::new("damaged-split");
    let ko: InstrumentId = "KO".parse().unwrap();
    let kind = SegmentKind::Bars1d;
    run(&router, &v.1, &ko, 200).await.unwrap();
    std::fs::write(month_file(&v, &ko, kind, 200), b"half a file").unwrap();
    venue.lock().unwrap().split = 4;
    // Only the last days are asked for, and they show the split.
    assert!(run(&router, &v.1, &ko, 3).await.unwrap().redownloaded);
    let bars = assert_days(&v.1, &ko, 200);
    let highest = bars.iter().map(|b| b.close.as_decimal()).max().unwrap();
    assert_eq!(highest, dec!(1750));
    assert_eq!(set_aside(&v), [b"half a file"]);
}

/// Two damaged months are one hole of two pages, and the second page fails.
#[tokio::test]
async fn a_repair_that_stops_half_way_changes_nothing() {
    let (venue, router) = stub().await;
    let v = TempVault::new("damaged-half");
    let ko: InstrumentId = "KO".parse().unwrap();
    let kind = SegmentKind::Bars1d;
    run(&router, &v.1, &ko, 700).await.unwrap();
    // A year of damaged months needs more than one request.
    let files: Vec<_> = (100..500)
        .step_by(28)
        .map(|ago| month_file(&v, &ko, kind, ago))
        .collect();
    for file in &files {
        std::fs::write(file, b"half a file").unwrap();
    }
    venue.lock().unwrap().requests.clear();
    venue.lock().unwrap().serve = Some(1);
    for _ in 0..2 {
        let err = load_bars(&router, &v.1, &ko, kind, None, None).await;
        assert!(format!("{:#}", err.unwrap_err()).contains("damaged"));
        for file in &files {
            assert_eq!(std::fs::read(file).unwrap(), b"half a file");
        }
    }
    venue.lock().unwrap().serve = None;
    load_bars(&router, &v.1, &ko, kind, None, None)
        .await
        .unwrap();
    assert_days(&v.1, &ko, 700);
}

#[tokio::test]
async fn a_narrow_request_brings_back_the_whole_damaged_month() {
    let (_venue, router) = stub().await;
    let kind = SegmentKind::Bars1d;
    let ko: InstrumentId = "KO".parse().unwrap();
    // Within the month, and just after it, where a download reaches back a week. The oldest month has
    // five days, and no saved bars before it.
    let five_days = |ago: &i64| day_of(days_ago(ago - 5)).ends_with("-01");
    let oldest = (170..210).find(five_days).unwrap();
    for (nth, days_after) in [(2, -3), (2, 2), (0, -3), (0, 2)] {
        let v = TempVault::new(&format!("damaged-narrow-{nth}-{days_after}"));
        run(&router, &v.1, &ko, oldest).await.unwrap();
        let segments = v.1.list_segments(Some(&ko)).unwrap();
        let month = &segments[nth];
        std::fs::write(v.0.join(&month.rel_path), b"half a file").unwrap();
        // The newest days are always asked for again, so this makes a hole after the month.
        let from = month.max_ts_ns + 1 + days_after * DAY_NS;
        v.1.cut_coverage(&ko, kind, from.max(month.max_ts_ns + 1), from + 9 * DAY_NS)
            .unwrap();
        let (bars, _) = load_from(None, &router, &v.1, &ko, kind, Some(from), None, 0)
            .await
            .unwrap();
        assert_eq!(bars[0].open_ts_ns, from);
        assert_days(&v.1, &ko, oldest);
    }
}

#[tokio::test]
async fn a_wrong_scale_in_the_header_is_damage() {
    let (_venue, router) = stub().await;
    let v = TempVault::new("damaged-scale");
    let ko: InstrumentId = "KO".parse().unwrap();
    let kind = SegmentKind::Bars1d;
    run(&router, &v.1, &ko, 200).await.unwrap();
    let whole = assert_days(&v.1, &ko, 200);
    let file = month_file(&v, &ko, kind, 100);
    let mut bytes = std::fs::read(&file).unwrap();
    // The checksum covers only the bars, and every price is now a tenth.
    bytes[5] += 1;
    std::fs::write(&file, &bytes).unwrap();
    let offline = load_bars(&router_to_nowhere(), &v.1, &ko, kind, None, None).await;
    assert!(offline.is_err());
    let bars = load_bars(&router, &v.1, &ko, kind, None, None)
        .await
        .unwrap();
    assert_eq!(bars, whole);
}

/// How many days ago each bar opened.
fn ago(bars: &[Bar]) -> Vec<i64> {
    bars.iter()
        .map(|b| today() - b.open_ts_ns / DAY_NS)
        .collect()
}

#[tokio::test]
async fn days_without_trading_are_left_out_for_indian_shares() {
    let kind = SegmentKind::Bars1d;
    let idle = [40, 20, 19];
    let traded: Vec<i64> = (1..=60).rev().filter(|d| !idle.contains(d)).collect();
    let all: Vec<i64> = (1..=60).rev().collect();
    for (symbol, no_volume, want) in [
        ("INFY.NS", false, &traded),
        ("TATASTEEL.BO", false, &traded),
        // A price that stands still says nothing where no volume is known, as for a fund.
        ("0P0000XVSO.BO", true, &all),
        ("KO", false, &all),
    ] {
        let (venue, router) = stub().await;
        venue.lock().unwrap().idle = idle.iter().map(|d| today() - d).collect();
        venue.lock().unwrap().no_volume = no_volume;
        let v = TempVault::new(&format!("idle-{symbol}"));
        let id: InstrumentId = symbol.parse().unwrap();
        for _ in 0..2 {
            run(&router, &v.1, &id, 60).await.unwrap();
            let saved = v.1.read_bars(&id, kind, i64::MIN, i64::MAX).unwrap();
            assert_eq!(&ago(&saved), want, "{symbol}");
        }
    }
}

/// The day before one without trading is left out. Its price must not come back as that of the other.
#[tokio::test]
async fn days_without_trading_after_a_day_that_is_left_out_go_too() {
    let (venue, router) = stub().await;
    let v = TempVault::new("idle-odd");
    let infy: InstrumentId = "INFY.NS".parse().unwrap();
    // The last day of the first page is an odd one as well.
    let edge = 700 - 299;
    venue.lock().unwrap().odd = vec![today() - edge, today() - 40, today() - 20];
    venue.lock().unwrap().idle = [edge - 1, 39, 38].map(|d| today() - d).to_vec();
    let gone = [edge, edge - 1, 40, 39, 38, 20];
    let want: Vec<i64> = (1..=700).rev().filter(|d| !gone.contains(d)).collect();
    for _ in 0..2 {
        run(&router, &v.1, &infy, 700).await.unwrap();
        let saved =
            v.1.read_bars(&infy, SegmentKind::Bars1d, i64::MIN, i64::MAX);
        assert_eq!(ago(&saved.unwrap()), want);
    }
}

/// Keeps what a download says.
#[derive(Default)]
struct Told(Mutex<Vec<String>>);

impl Reporter for Told {
    fn note(&self, note: Note<'_>) {
        if let Note::Odd { id, odd } = note {
            let texts = stockwise_venues::history::odd_texts(id, odd);
            self.0.lock().unwrap().extend(texts);
        }
    }

    fn warn(&self, text: &str) {
        self.0.lock().unwrap().push(text.to_string());
    }
}

impl Told {
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

/// The damaged months need two pages, each with a day that is left out.
#[tokio::test]
async fn a_repair_names_the_days_it_leaves_out_once_and_the_month_is_whole() {
    let (venue, router) = stub().await;
    let v = TempVault::new("damaged-odd");
    let ko: InstrumentId = "KO".parse().unwrap();
    let kind = SegmentKind::Bars1d;
    let odd = [450, 449, 448, 447, 130];
    venue.lock().unwrap().odd = odd.iter().map(|d| today() - d).collect();
    run(&router, &v.1, &ko, 700).await.unwrap();
    let whole = v.1.read_bars(&ko, kind, i64::MIN, i64::MAX).unwrap();
    assert_eq!(whole.len(), 700 - odd.len());
    for ago in (100..500).step_by(28) {
        std::fs::write(month_file(&v, &ko, kind, ago), b"half a file").unwrap();
    }
    venue.lock().unwrap().requests.clear();
    let told = Told::default();
    let sync = stockwise_venues::history::sync;
    let range = (days_ago(700), now_ns());
    sync(&router, &v.1, &ko, kind, range.0, range.1, &told)
        .await
        .unwrap();
    assert!(venue.lock().unwrap().requests.len() >= 3);
    let said = told.take();
    let named: Vec<_> = said.iter().filter(|t| t.contains("left out")).collect();
    assert_eq!(named.len(), 1, "{said:?}");
    for ago in odd {
        assert!(named[0].contains(&day_of(days_ago(ago))), "{said:?}");
    }
    assert!(!said.iter().any(|t| t.contains("has only")), "{said:?}");
    assert_eq!(v.1.read_bars(&ko, kind, i64::MIN, i64::MAX).unwrap(), whole);
    assert!(v.1.damaged(&ko, kind).unwrap().is_empty());
    // Nothing is left to repair or to tell.
    sync(&router, &v.1, &ko, kind, range.0, range.1, &told)
        .await
        .unwrap();
    assert_eq!(told.take(), Vec::<String>::new());
}

/// Every day of a damaged month is left out now: the month is given up, and not asked for for ever.
#[tokio::test]
async fn a_damaged_month_with_only_impossible_prices_does_not_stay_damaged() {
    let (venue, router) = stub().await;
    let v = TempVault::new("damaged-all-odd");
    let ko: InstrumentId = "KO".parse().unwrap();
    let kind = SegmentKind::Bars1d;
    run(&router, &v.1, &ko, 200).await.unwrap();
    std::fs::write(month_file(&v, &ko, kind, 100), b"half a file").unwrap();
    let month = day_of(days_ago(100))[..7].to_string();
    let of_month: Vec<i64> = (1..200)
        .filter(|ago| day_of(days_ago(*ago)).starts_with(&month))
        .collect();
    venue.lock().unwrap().odd = of_month.iter().map(|d| today() - d).collect();
    let told = Told::default();
    let sync = stockwise_venues::history::sync;
    sync(&router, &v.1, &ko, kind, days_ago(200), now_ns(), &told)
        .await
        .unwrap();
    assert!(v.1.damaged(&ko, kind).unwrap().is_empty());
    let left = v.1.read_bars(&ko, kind, i64::MIN, i64::MAX).unwrap();
    assert_eq!(left.len(), 200 - of_month.len());
    // Good bars that do not come back are said to be missing, with the reason.
    let said = told.take();
    let n = of_month.len();
    let want = format!(
        "has only 0 of the {n} bars that were saved of {} for {month}, and {n} with prices nobody can \
         have traded at, which were left out",
        ko.canonical()
    );
    assert!(said.iter().any(|t| t.contains(&want)), "{said:?}");
}

#[tokio::test]
async fn days_without_trading_that_were_saved_before_are_not_tested() {
    let (venue, router) = stub().await;
    let v = TempVault::new("idle-saved");
    let kind = SegmentKind::Bars1d;
    let infy: InstrumentId = "INFY.NS".parse().unwrap();
    venue.lock().unwrap().idle = vec![today() - 40, today() - 20];
    let bars = router
        .fetch_bars_between(&infy, "1d", days_ago(60), now_ns())
        .await
        .unwrap();
    assert_eq!(bars.len(), 60);
    v.1.write_bars(&infy, kind, &bars).unwrap();
    v.1.add_coverage(&infy, kind, days_ago(60), days_ago(1))
        .unwrap();
    // One in the days before the test, one in the test.
    let (from, lead) = (Some(days_ago(30)), 25 * DAY_NS);
    let (bars, _) = load_from(None, &router, &v.1, &infy, kind, from, None, lead)
        .await
        .unwrap();
    let want: Vec<i64> = (1..=55).rev().filter(|d| ![40, 20].contains(d)).collect();
    assert_eq!(ago(&bars), want);
    // Also when the test starts on such a day.
    let from = Some(days_ago(20));
    let (bars, _) = load_from(None, &router, &v.1, &infy, kind, from, None, 0)
        .await
        .unwrap();
    assert_eq!(ago(&bars), (1..=19).rev().collect::<Vec<_>>());
}

/// A download reaches a week into its neighbours, and so from a gap into a damaged month.
#[tokio::test]
async fn a_gap_beside_a_damaged_month_does_not_move_its_file() {
    let kind = SegmentKind::Bars1d;
    let ko: InstrumentId = "KO".parse().unwrap();
    for before in [true, false] {
        let (venue, router) = stub().await;
        let v = TempVault::new(&format!("damaged-beside-{before}"));
        run(&router, &v.1, &ko, 200).await.unwrap();
        let month = v.1.list_segments(Some(&ko)).unwrap()[2].clone();
        let file = v.0.join(&month.rel_path);
        std::fs::write(&file, b"half a file").unwrap();
        let (first, last) = if before {
            (month.min_ts_ns - 12 * DAY_NS, month.min_ts_ns - 3 * DAY_NS)
        } else {
            (month.max_ts_ns + 3 * DAY_NS, month.max_ts_ns + 12 * DAY_NS)
        };
        v.1.cut_coverage(&ko, kind, first, last).unwrap();
        // One answer is enough for the month and the gap together, and none for the newest days.
        for (answers, moved) in [(0, false), (1, true)] {
            venue.lock().unwrap().requests.clear();
            venue.lock().unwrap().serve = Some(answers);
            let loaded = load_bars(&router, &v.1, &ko, kind, None, None).await;
            assert_eq!(loaded.is_ok(), moved, "{before} {answers}");
            let untouched = std::fs::read(&file).unwrap() == b"half a file";
            assert_eq!(untouched, !moved, "{before} {answers}");
        }
        assert_days(&v.1, &ko, 200);
    }
}

/// As when the program is killed while it saves: some months are there again and the others are not.
#[tokio::test]
async fn a_repair_that_stops_while_saving_leaves_the_rest_damaged() {
    let (venue, router) = stub().await;
    let v = TempVault::new("damaged-saving");
    let ko: InstrumentId = "KO".parse().unwrap();
    let kind = SegmentKind::Bars1d;
    run(&router, &v.1, &ko, 700).await.unwrap();
    // More than one request has the answers for these.
    for ago in (100..500).step_by(28) {
        std::fs::write(month_file(&v, &ko, kind, ago), b"half a file").unwrap();
    }
    let month = &day_of(days_ago(130))[..7];
    let catalog = rusqlite::Connection::open(v.0.join("catalog.db")).unwrap();
    catalog
        .execute_batch(&format!(
            "CREATE TRIGGER stop BEFORE INSERT ON segments WHEN NEW.period = '{month}'
             BEGIN SELECT RAISE(ABORT, 'stopped here'); END;"
        ))
        .unwrap();
    let stopped = load_bars(&router, &v.1, &ko, kind, None, None).await;
    assert!(format!("{:#}", stopped.unwrap_err()).contains("stopped here"));
    catalog.execute_batch("DROP TRIGGER stop;").unwrap();

    // The month that is only half there, or not at all, is not passed off as prices.
    let nowhere = router_to_nowhere();
    let err = load_bars(&nowhere, &v.1, &ko, kind, None, None).await;
    let err = format!("{:#}", err.unwrap_err());
    assert!(err.contains("damaged or gone"), "{err}");
    let recent = load_bars(&nowhere, &v.1, &ko, kind, Some(days_ago(20)), None).await;
    assert_eq!(recent.unwrap().len(), 20);

    venue.lock().unwrap().requests.clear();
    load_bars(&router, &v.1, &ko, kind, None, None)
        .await
        .unwrap();
    assert_days(&v.1, &ko, 700);
}

/// The download for one month reaches a week into the next, which is damaged as well.
#[tokio::test]
async fn a_damaged_month_beside_the_one_asked_for_is_not_half_repaired() {
    let kind = SegmentKind::Bars1d;
    let ko: InstrumentId = "KO".parse().unwrap();
    for (asked, beside) in [(2, 3), (3, 2)] {
        let (_venue, router) = stub().await;
        let v = TempVault::new(&format!("damaged-both-{asked}"));
        run(&router, &v.1, &ko, 200).await.unwrap();
        let segments = v.1.list_segments(Some(&ko)).unwrap();
        for nth in [asked, beside] {
            std::fs::write(v.0.join(&segments[nth].rel_path), b"half a file").unwrap();
        }
        let from = segments[asked].min_ts_ns + 12 * DAY_NS;
        let to = from + 3 * DAY_NS;
        load_bars(&router, &v.1, &ko, kind, Some(from), Some(to))
            .await
            .unwrap();
        assert_days(&v.1, &ko, 200);
    }
}

/// The catalog lost the month, as when it was made anew, and only its damaged file is left.
#[tokio::test]
async fn a_repair_of_a_month_that_is_not_listed_can_be_interrupted_too() {
    let (_venue, router) = stub().await;
    let v = TempVault::new("damaged-unlisted");
    let ko: InstrumentId = "KO".parse().unwrap();
    let kind = SegmentKind::Bars1d;
    run(&router, &v.1, &ko, 200).await.unwrap();
    let file = month_file(&v, &ko, kind, 100);
    std::fs::write(&file, b"half a file").unwrap();
    let month = &day_of(days_ago(100))[..7];
    let catalog = rusqlite::Connection::open(v.0.join("catalog.db")).unwrap();
    catalog
        .execute_batch(&format!(
            "DELETE FROM segments WHERE period = '{month}';
             CREATE TRIGGER stop BEFORE INSERT ON segments
             WHEN NEW.period = '{month}' AND NEW.record_count > 0
             BEGIN SELECT RAISE(ABORT, 'stopped here'); END;"
        ))
        .unwrap();
    let stopped = load_bars(&router, &v.1, &ko, kind, None, None).await;
    assert!(format!("{:#}", stopped.unwrap_err()).contains("stopped here"));
    catalog.execute_batch("DROP TRIGGER stop;").unwrap();
    assert_eq!(set_aside(&v), [b"half a file"]);
    assert!(!file.exists());

    let offline = load_bars(&router_to_nowhere(), &v.1, &ko, kind, None, None).await;
    let err = format!("{:#}", offline.unwrap_err());
    assert!(err.contains("damaged or gone"), "{err}");
    load_bars(&router, &v.1, &ko, kind, None, None)
        .await
        .unwrap();
    assert_days(&v.1, &ko, 200);
}

/// Prices of a month with a very high one are saved with fewer decimals than the venue gives.
#[tokio::test]
async fn a_damaged_month_with_rounded_prices_comes_back_whole() {
    let (venue, router) = stub().await;
    {
        let mut venue = venue.lock().unwrap();
        venue.split = 1_000;
        venue.decimals = ".0999999046325684";
        venue.dear = Some(today() - 100);
    }
    let v = TempVault::new("damaged-rounded");
    let elcid: InstrumentId = "ELCIDIN.BO".parse().unwrap();
    let kind = SegmentKind::Bars1d;
    run(&router, &v.1, &elcid, 200).await.unwrap();
    let whole = assert_days(&v.1, &elcid, 200);
    let decimals = |ago: i64| {
        let bar = &whole[usize::try_from(200 - ago).unwrap()];
        bar.close.as_decimal().normalize().scale()
    };
    let most = |ago: std::ops::Range<i64>| ago.map(decimals).max().unwrap();
    assert!(most(99..102) < 14 && most(30..50) > 14, "one is rounded");
    assert_eq!(v.1.damaged(&elcid, kind).unwrap(), []);

    let file = month_file(&v, &elcid, kind, 100);
    let good = std::fs::read(&file).unwrap();
    let mut wrong_scale = good.clone();
    wrong_scale[5] += 1;
    for bad in [b"half a file".to_vec(), wrong_scale] {
        std::fs::write(&file, bad).unwrap();
        venue.lock().unwrap().requests.clear();
        let bars = load_bars(&router, &v.1, &elcid, kind, None, None)
            .await
            .unwrap();
        assert_eq!(bars, whole);
        // One for the month and one for the newest days: no split was seen in the rounded prices.
        assert_eq!(venue.lock().unwrap().requests.len(), 2);
        assert_eq!(std::fs::read(&file).unwrap(), good);
        assert_eq!(v.1.damaged(&elcid, kind).unwrap(), []);
        assert!(v.1.verify_all(None).unwrap().iter().all(|r| r.ok));
    }
}

/// The day before is in another month, whose prices are not rounded.
#[tokio::test]
async fn a_day_without_trading_is_known_by_a_rounded_price_too() {
    let v = TempVault::new("idle-rounded");
    let kind = SegmentKind::Bars1d;
    let elcid: InstrumentId = "ELCIDIN.BO".parse().unwrap();
    let first = (40..80)
        .find(|ago| day_of(days_ago(*ago)).ends_with("-01"))
        .unwrap();
    let bar = |ago: i64, price: Decimal, volume: Decimal| {
        let price = Price::try_new(price).unwrap();
        Bar {
            instrument: elcid.clone(),
            open_ts_ns: days_ago(ago),
            close_ts_ns: days_ago(ago) + DAY_NS - 1,
            open: price,
            high: price,
            low: price,
            close: price,
            volume,
        }
    };
    let long = dec!(2.0999999046325684);
    let bars = [
        bar(first + 1, long, dec!(5)),
        bar(first, long, dec!(0)),
        // A price that moved by the smallest step is another matter.
        bar(first - 1, dec!(2.1001), dec!(0)),
        bar(first - 2, dec!(225000), dec!(5)),
    ];
    v.1.write_bars(&elcid, kind, &bars).unwrap();
    let loaded = load_bars(&router_to_nowhere(), &v.1, &elcid, kind, None, None)
        .await
        .unwrap();
    assert_eq!(ago(&loaded), [first + 1, first - 1, first - 2]);
}

/// An older version saved an Indian day as soon as normal trading had ended.
#[tokio::test]
async fn an_indian_day_saved_before_its_closing_auction_is_not_used_until_it_is_over() {
    let v = TempVault::new("early-close");
    let infy: InstrumentId = "INFY.NS".parse().unwrap();
    let day = |ended_ns: i64| {
        let price = Price::try_new(dec!(100)).unwrap();
        Bar {
            instrument: infy.clone(),
            open_ts_ns: ended_ns - 25 * DAY_NS / 96,
            close_ts_ns: ended_ns - 1,
            open: price,
            high: price,
            low: price,
            close: price,
            volume: dec!(5),
        }
    };
    let minute = DAY_NS / 1_440;
    let kind = SegmentKind::Bars1d;
    // Exactly one day apart, as real ones are: the vault keeps one daily bar for each UTC day.
    let ended = now_ns() - 10 * minute;
    let (before, early) = (day(ended - DAY_NS), day(ended));
    v.1.write_bars(&infy, kind, &[before.clone(), early])
        .unwrap();
    let nowhere = router_to_nowhere();
    let start = Some(before.open_ts_ns);
    let used = load_bars(&nowhere, &v.1, &infy, kind, start, None).await;
    assert_eq!(used.unwrap(), [before]);

    // Later the price of the auction is there, and it takes the place of the early one for good.
    let v = TempVault::new("early-close-replaced");
    let ended = now_ns() - 40 * minute;
    let (before, early) = (day(ended - DAY_NS), day(ended));
    let mut official = early.clone();
    official.close = Price::try_new(dec!(101)).unwrap();
    official.high = official.close;
    v.1.write_bars(&infy, kind, &[before.clone(), early.clone()])
        .unwrap();
    v.1.add_coverage(&infy, kind, before.open_ts_ns, early.open_ts_ns)
        .unwrap();
    let start = Some(before.open_ts_ns);
    let want = [before, official];
    let feed = Given(want.to_vec());
    let used = load_bars(&feed, &v.1, &infy, kind, start, None).await;
    assert_eq!(used.unwrap(), want);
    let used = load_bars(&nowhere, &v.1, &infy, kind, start, None).await;
    assert_eq!(used.unwrap(), want, "saved");
}

/// Answers with these bars.
struct Given(Vec<Bar>);

#[async_trait::async_trait]
impl MarketFeed for Given {
    fn id(&self) -> &'static str {
        "given"
    }

    async fn fetch_quote(&self, _: &InstrumentId) -> Result<stockwise_types::Tick, VenueError> {
        Err(VenueError::Disconnected("test".into()))
    }

    async fn fetch_bars(
        &self,
        _: &InstrumentId,
        _: &str,
        _: usize,
    ) -> Result<Vec<Bar>, VenueError> {
        Ok(self.0.clone())
    }

    async fn fetch_bars_between(
        &self,
        _: &InstrumentId,
        _: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<Vec<Bar>, VenueError> {
        let asked = |b: &&Bar| (from_ns..=to_ns).contains(&b.open_ts_ns);
        Ok(self.0.iter().filter(asked).cloned().collect())
    }
}
