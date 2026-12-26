use super::*;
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
    let param = |name: &str| -> i64 {
        path.split(['?', '&'])
            .find_map(|p| p.strip_prefix(name)?.strip_prefix('='))
            .unwrap()
            .parse()
            .unwrap()
    };
    let price = |day: i64| 1_000 * (1 + day % 7) / venue.split.max(1);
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
    let days: Vec<i64> = ((p1 / DAY)..=today())
        .filter(|d| (p1..p2).contains(&(d * DAY)))
        .collect();
    let list = |f: &dyn Fn(i64) -> i64| {
        let v: Vec<String> = days.iter().map(|&d| f(d).to_string()).collect();
        v.join(",")
    };
    let prices = list(&price);
    let wide = i64::from(venue.session_price.is_some());
    let highs = list(&|d| price(d) + 50 * wide);
    let lows = list(&|d| price(d) - 50 * wide);
    let closes: Vec<String> = days
        .iter()
        .map(|&d| match venue.no_close {
            Some(day) if day == d => "null".to_string(),
            _ => price(d).to_string(),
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
        r#"{{"chart":{{"result":[{{"meta":{{{last}"currentTradingPeriod":{{"regular":{{"start":{start},"end":{end}}}}}}},"events":{{"dividends":{{{events}}}}},"timestamp":[{}],"indicators":{{"quote":[{{"open":[{prices}],"high":[{highs}],"low":[{lows}],"close":[{closes}],"volume":[{}]}}]}}}}]}}}}"#,
        list(&stamp),
        list(&|_| venue.split.max(1)),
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
