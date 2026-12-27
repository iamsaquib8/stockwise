use super::super::tests::{reply, servers};
use super::*;
use async_trait::async_trait;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use stockwise_types::{Bar, Qty};
use stockwise_venues::MemoryKeyring;
use tokio::sync::mpsc::UnboundedReceiver;

/// Tuesday 2026-12-22 15:04:00 UTC, while New York trades.
const NOW: i64 = 1_797_951_840 * SECOND;
const SECOND: i64 = 1_000_000_000;
const MINUTE: i64 = 60 * SECOND;
const HOUR: i64 = 60 * MINUTE;

struct Folder(PathBuf);

impl Folder {
    fn new(tag: &str) -> Self {
        let name = format!("stockwise-alert-check-{tag}-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn notes(&self) -> PathBuf {
        self.0.join("alerts.db")
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn px(raw: &str) -> Price {
    Price::try_new(Decimal::from_str(raw).unwrap()).unwrap()
}

/// The prices that a source gives. A share without one does not answer.
#[derive(Default)]
struct Feed {
    quotes: HashMap<InstrumentId, (Tick, Option<Price>)>,
    bars: Vec<Bar>,
}

impl Feed {
    fn of(symbol: &str, price: &str, ts_ns: i64) -> Self {
        Self::default().and(symbol, price, ts_ns)
    }

    /// Changes are measured from 100.
    fn and(mut self, symbol: &str, price: &str, ts_ns: i64) -> Self {
        let id: InstrumentId = symbol.parse().unwrap();
        let tick = Tick {
            instrument: id.clone(),
            ts_ns,
            last: px(price),
            size: Qty::default(),
            bid: None,
            ask: None,
            session: SessionState::Regular,
        };
        self.quotes.insert(id, (tick, Some(px("100"))));
        self
    }
}

#[async_trait]
impl MarketFeed for Feed {
    fn id(&self) -> &str {
        "test"
    }

    async fn fetch_quote(&self, id: &InstrumentId) -> Result<Tick, VenueError> {
        Ok(self.fetch_quote_with_prev_close(id).await?.0)
    }

    async fn fetch_quote_with_prev_close(
        &self,
        id: &InstrumentId,
    ) -> Result<(Tick, Option<Price>), VenueError> {
        // Another start gets its turn here.
        tokio::task::yield_now().await;
        let quote = self.quotes.get(id).cloned();
        quote.ok_or_else(|| VenueError::Timeout("test".into()))
    }

    async fn fetch_bars(
        &self,
        _: &InstrumentId,
        _: &str,
        _: usize,
    ) -> Result<Vec<Bar>, VenueError> {
        Ok(self.bars.clone())
    }

    async fn fetch_bars_between(
        &self,
        _: &InstrumentId,
        _: &str,
        _: i64,
        _: i64,
    ) -> Result<Vec<Bar>, VenueError> {
        Ok(self.bars.clone())
    }
}

fn spec(when: &str, notify: &[&str]) -> AlertSpec {
    AlertSpec {
        when: when.into(),
        note: None,
        notify: notify.iter().map(ToString::to_string).collect(),
    }
}

/// A webhook on this computer that answers with `statuses` in turn, then with the last of them.
async fn webhook(statuses: &[&str]) -> (Courier, UnboundedReceiver<String>) {
    let replies = statuses.iter().map(|status| reply(status, "")).collect();
    let (url, seen) = servers(replies).await;
    let courier = Courier::with(Arc::new(move |target| {
        // Only the webhook has an address.
        let url = (target == super::super::Target::Webhook).then(|| url.clone());
        super::super::notify::lookup(target, None, url, &MemoryKeyring::new())
    }));
    (courier, seen)
}

fn arrived(seen: &mut UnboundedReceiver<String>) -> Vec<Value> {
    let mut all = Vec::new();
    while let Ok(request) = seen.try_recv() {
        let body = request.split_once("\r\n\r\n").map_or("", |(_, body)| body);
        all.push(serde_json::from_str(body).unwrap());
    }
    all
}

/// What one start finds, sends and ends with.
async fn start(
    folder: &Folder,
    feed: &Feed,
    specs: &[AlertSpec],
    courier: &Courier,
    now_ns: i64,
) -> (Vec<&'static str>, Sent, Result<()>) {
    let clock = move || now_ns;
    let (rows, failure) = check(feed, specs, &folder.notes(), false, &clock)
        .await
        .unwrap();
    let sent = send(&folder.notes(), &rows, courier, &clock).await.unwrap();
    let end = finish(&rows, &sent, failure);
    (rows.iter().map(|row| row.found.key()).collect(), sent, end)
}

/// The results of starts five minutes apart, one for each price, and what they sent.
async fn play(tag: &str, when: &str, prices: &[&str]) -> (Vec<&'static str>, Vec<Value>) {
    let folder = Folder::new(tag);
    let specs = [spec(when, &["webhook"])];
    let symbol = when.split_whitespace().next().unwrap();
    let (courier, mut seen) = webhook(&["200 OK"]).await;
    let mut found = Vec::new();
    for (price, n) in prices.iter().zip(0..) {
        let at = NOW + n * 5 * MINUTE;
        let feed = Feed::of(symbol, price, at);
        let (keys, _, end) = start(&folder, &feed, &specs, &courier, at).await;
        end.unwrap();
        found.extend(keys);
    }
    (found, arrived(&mut seen))
}

#[tokio::test]
async fn an_alert_is_told_once_and_again_only_after_it_was_clearly_false() {
    let prices = ["349", "351", "352", "349.9", "351", "349", "351"];
    let (found, told) = play("again", "AAPL > 350", &prices).await;
    let want = [
        "not_reached",
        "fired",
        "still_true",
        "still_true",
        "still_true",
        "not_reached",
        "fired",
    ];
    assert_eq!(found, want);
    assert_eq!(told.len(), 2);
    let text = told[0]["message"].as_str().unwrap();
    assert_eq!(text, "ALERT: AAPL is above 350 (351 at 15:09 UTC)");
    assert_ne!(told[0]["id"], told[1]["id"]);
    // As in `watch`, one that is true from the start is told, and says so.
    let (found, told) = play("start", "AAPL < 350", &["340", "341"]).await;
    assert_eq!(found, ["fired", "still_true"]);
    let text = told[0]["message"].as_str().unwrap();
    assert!(text.ends_with("already true at the first check"), "{text}");
}

#[tokio::test]
async fn crosses_compares_with_the_check_before() {
    let prices = ["340", "351", "352", "345"];
    let (found, told) = play("crosses", "AAPL crosses 350", &prices).await;
    assert_eq!(found, ["noted", "fired", "not_reached", "fired"]);
    let text = |n: usize| told[n]["message"].as_str().unwrap();
    assert!(text(0).contains("crossed above 350"), "{}", text(0));
    assert!(text(1).contains("crossed below 350"), "{}", text(1));
}

#[tokio::test]
async fn a_message_that_was_refused_is_sent_by_the_next_start_and_then_never_again() {
    let folder = Folder::new("refused");
    let specs = [spec("AAPL > 350", &["webhook"])];
    let (courier, mut seen) = webhook(&["400 Bad Request", "200 OK"]).await;
    let feed = |minutes| Feed::of("AAPL", "351", NOW + minutes * MINUTE);
    let (found, sent, end) = start(&folder, &feed(0), &specs, &courier, NOW).await;
    assert_eq!((found[0], sent.sent.len()), ("fired", 0));
    let why = end.unwrap_err().to_string();
    assert!(why.contains("a message did not go out (webhook: "), "{why}");
    let later = NOW + 20 * MINUTE;
    // The condition is still true, so nothing new is found. The old message goes out.
    let (found, sent, end) = start(&folder, &feed(20), &specs, &courier, later).await;
    end.unwrap();
    assert_eq!((found[0], sent.sent.len()), ("still_true", 1));
    let (_, sent, end) = start(&folder, &feed(25), &specs, &courier, later + 5 * MINUTE).await;
    end.unwrap();
    assert!(sent.sent.is_empty());
    let told = arrived(&mut seen);
    assert_eq!(told.len(), 2, "{told:?}");
    assert_eq!(told[0]["id"], told[1]["id"]);
    assert_eq!(told[0]["message"], told[1]["message"]);
}

#[tokio::test]
async fn an_old_price_is_judged_once_and_told_as_old() {
    let folder = Folder::new("old");
    let specs = [spec("AAPL > 350", &["webhook"])];
    let (courier, mut seen) = webhook(&["200 OK"]).await;
    start(
        &folder,
        &Feed::of("AAPL", "340", NOW),
        &specs,
        &courier,
        NOW,
    )
    .await
    .2
    .unwrap();
    // Checked at night and in the morning: the last price of the day came after the check before.
    let last = NOW + 6 * HOUR;
    let feed = Feed::of("AAPL", "351", last);
    for (hours, want) in [(9, "fired"), (10, "still_true"), (22, "still_true")] {
        let (found, ..) = start(&folder, &feed, &specs, &courier, NOW + hours * HOUR).await;
        assert_eq!(found, [want], "{hours}");
    }
    let told = arrived(&mut seen);
    assert_eq!(told.len(), 1);
    let text = told[0]["message"].as_str().unwrap();
    assert!(
        text.contains("(351 at 2026-12-22 21:04 UTC, the last price there is)"),
        "{text}"
    );
    // A source that falls back to a price from before says nothing about now.
    let before = Feed::of("AAPL", "340", NOW + HOUR);
    let (found, ..) = start(&folder, &before, &specs, &courier, NOW + 23 * HOUR).await;
    assert_eq!(found, ["still_true"]);
    let (found, ..) = start(&folder, &feed, &specs, &courier, NOW + 24 * HOUR).await;
    assert_eq!(found, ["still_true"]);
    assert!(arrived(&mut seen).is_empty());
}

#[tokio::test]
async fn a_change_is_told_once_a_session_however_long_the_pause_was() {
    let folder = Folder::new("change");
    let specs = [spec("INFY.NS +5%", &["webhook"])];
    let (courier, mut seen) = webhook(&["200 OK"]).await;
    // Mumbai on 23 December: 09:20, and the price of the closing auction at 15:38.
    let morning = NOW + 12 * HOUR + 46 * MINUTE;
    let evening = morning + 6 * HOUR + 18 * MINUTE;
    let next = morning + 24 * HOUR;
    let mut found = Vec::new();
    for (price, at, now) in [
        ("106", morning, morning),
        ("107", evening, evening + MINUTE),
        ("107", evening, next - 2 * HOUR),
        ("106", next, next),
    ] {
        let feed = Feed::of("INFY.NS", price, at);
        found.extend(start(&folder, &feed, &specs, &courier, now).await.0);
    }
    assert_eq!(found, ["fired", "still_true", "still_true", "fired"]);
    assert_eq!(arrived(&mut seen).len(), 2);
    // Coins have no sessions: midnight is no news.
    let specs = [spec("BTC-USD +5%", &[])];
    let mut found = Vec::new();
    for hours in [0, 8, 16] {
        let at = NOW + hours * HOUR;
        let feed = Feed::of("BTC-USD", "106", at);
        found.extend(start(&folder, &feed, &specs, &courier, at).await.0);
    }
    assert_eq!(found, ["fired", "still_true", "still_true"]);
}

#[tokio::test]
async fn a_change_counts_for_the_last_price_of_regular_trading_and_not_for_one_after_hours() {
    let folder = Folder::new("hours");
    let specs = [spec("AAPL +5%", &["webhook"])];
    let (courier, mut seen) = webhook(&["200 OK"]).await;
    // New York closes at 21:00 UTC. The check comes in the evening.
    let close = NOW + 5 * HOUR + 56 * MINUTE;
    let evening = close + 2 * HOUR;
    let mut feed = Feed::of("AAPL", "106", evening);
    for (session, want) in [
        (SessionState::PostMarket, "waiting"),
        (SessionState::PreMarket, "waiting"),
        (SessionState::Regular, "fired"),
    ] {
        let (tick, _) = feed.quotes.values_mut().next().unwrap();
        tick.session = session;
        if session == SessionState::Regular {
            tick.ts_ns = close;
        }
        let (found, _, end) = start(&folder, &feed, &specs, &courier, evening).await;
        end.unwrap();
        assert_eq!(found, [want], "{session:?}");
    }
    let told = arrived(&mut seen);
    assert_eq!(told.len(), 1);
    let text = told[0]["message"].as_str().unwrap();
    assert!(
        text.contains("21:00 UTC, the last price there is"),
        "{text}"
    );
}

#[tokio::test]
async fn two_starts_at_the_same_time_send_one_message() {
    let folder = Folder::new("both");
    let specs = [spec("AAPL > 350", &["webhook"])];
    let (courier, mut seen) = webhook(&["200 OK"]).await;
    let below = Feed::of("AAPL", "340", NOW);
    start(&folder, &below, &specs, &courier, NOW)
        .await
        .2
        .unwrap();
    let feed = Feed::of("AAPL", "351", NOW + MINUTE);
    let one = || start(&folder, &feed, &specs, &courier, NOW + MINUTE);
    let (a, b, c) = tokio::join!(one(), one(), one());
    let mut found = [a.0[0], b.0[0], c.0[0]];
    found.sort_unstable();
    assert_eq!(found, ["fired", "still_true", "still_true"]);
    assert_eq!(arrived(&mut seen).len(), 1);
}

#[tokio::test]
async fn a_source_that_does_not_answer_is_never_not_reached() {
    let folder = Folder::new("silent");
    let specs = [
        spec("AAPL > 350", &["webhook"]),
        spec("INFY.NS > 1500", &["webhook"]),
        spec("COINBASE:BTC-USD spread > 0.05%", &[]),
        spec("COINBASE:BTC-USD imbalance > 0.6", &[]),
        spec("MSFT rsi(14) > 70", &[]),
    ];
    let (courier, mut seen) = webhook(&["200 OK"]).await;
    let feed = Feed::of("AAPL", "351", NOW);
    let (found, _, end) = start(&folder, &feed, &specs, &courier, NOW).await;
    // The others are checked and told all the same.
    let want = [
        "fired",
        "not_checked",
        "left_out",
        "left_out",
        "not_checked",
    ];
    assert_eq!(found, want);
    assert_eq!(arrived(&mut seen).len(), 1);
    let why = format!("{:#}", end.unwrap_err());
    assert!(why.contains("2 of 5 alerts could not be checked"), "{why}");
    assert!(why.contains("INFY.NS") && why.contains("MSFT"), "{why}");
    // What stood before stays: the share crossed while its source was silent.
    let feed = Feed::of("AAPL", "351", NOW).and("INFY.NS", "1510", NOW + MINUTE);
    let (found, ..) = start(&folder, &feed, &specs[..2], &courier, NOW + MINUTE).await;
    assert_eq!(found, ["still_true", "fired"]);
}

#[tokio::test]
async fn a_dry_run_sends_and_saves_nothing() {
    let folder = Folder::new("dry");
    let specs = [spec("AAPL > 350", &["webhook"])];
    let clock = || NOW;
    let feed = Feed::of("AAPL", "351", NOW);
    for _ in 0..2 {
        let (rows, _) = check(&feed, &specs, &folder.notes(), true, &clock)
            .await
            .unwrap();
        assert_eq!(rows[0].found.key(), "fired");
        let text = shown(&rows, &Sent::default(), true, OutputFormat::Human).unwrap();
        assert!(text.contains("would be sent to webhook"), "{text}");
        assert!(!folder.notes().exists());
    }
    // It knows what was told, and does not change it.
    let (courier, mut seen) = webhook(&["200 OK"]).await;
    let below = Feed::of("AAPL", "340", NOW);
    start(&folder, &below, &specs, &courier, NOW)
        .await
        .2
        .unwrap();
    let later = || NOW + MINUTE;
    let feed = Feed::of("AAPL", "351", NOW + MINUTE);
    let dry = check(&feed, &specs, &folder.notes(), true, &later).await;
    assert_eq!(dry.unwrap().0[0].found.key(), "fired");
    let (found, ..) = start(&folder, &feed, &specs, &courier, NOW + MINUTE).await;
    assert_eq!(found, ["fired"]);
    assert_eq!(arrived(&mut seen).len(), 1);
}

#[tokio::test]
async fn an_indicator_is_judged_on_every_bar_since_the_check_before() {
    let folder = Folder::new("bars");
    let specs = [spec("AAPL close crosses above sma(3)", &["webhook"])];
    let (courier, mut seen) = webhook(&["200 OK"]).await;
    let bars = |closes: &[&str]| -> Vec<Bar> {
        let bar = |(n, close): (i64, &&str)| Bar {
            instrument: "AAPL".parse().unwrap(),
            open_ts_ns: NOW + n * 24 * HOUR,
            close_ts_ns: NOW + n * 24 * HOUR + HOUR,
            open: px(close),
            high: px(close),
            low: px(close),
            close: px(close),
            volume: Decimal::ONE,
        };
        (0..).zip(closes).map(bar).collect()
    };
    let mut found = Vec::new();
    for closes in [
        &["10", "9", "8", "8"][..],
        &["10", "9", "8", "8"],
        // It crossed on the first of two days and stayed above on the second.
        &["10", "9", "8", "8", "12", "12"],
        &["10", "9", "8", "8", "12", "12"],
    ] {
        let feed = Feed {
            bars: bars(closes),
            ..Feed::default()
        };
        let now = NOW + 7 * 24 * HOUR;
        found.extend(start(&folder, &feed, &specs, &courier, now).await.0);
    }
    assert_eq!(found[..3], ["not_reached", "not_reached", "fired"]);
    assert_ne!(found[3], "fired");
    assert_eq!(arrived(&mut seen).len(), 1);
    // Too few bars is no answer.
    let feed = Feed {
        bars: bars(&["10"]),
        ..Feed::default()
    };
    let other = Folder::new("few");
    let (found, _, end) = start(&other, &feed, &specs, &courier, NOW).await;
    assert_eq!(found, ["not_checked"]);
    assert!(end.unwrap_err().to_string().contains("AAPL has 1"));
}

#[tokio::test]
async fn every_target_gets_its_message_and_equal_conditions_are_apart() {
    let folder = Folder::new("targets");
    let mut noted = spec("AAPL>350", &["webhook"]);
    noted.note = Some("sell half?".into());
    let specs = [spec("AAPL > 350", &["webhook", "slack", "webhook"]), noted];
    let (courier, mut seen) = webhook(&["200 OK"]).await;
    let feed = Feed::of("AAPL", "351", NOW);
    let (found, sent, end) = start(&folder, &feed, &specs, &courier, NOW).await;
    assert_eq!(found, ["fired", "fired"]);
    // Slack has no address here, which does not hold up the webhook.
    assert_eq!(sent.sent.len(), 2);
    assert_eq!(sent.failed[0].0, "slack");
    assert!(end.is_err());
    let told = arrived(&mut seen);
    assert!(told[1]["message"].as_str().unwrap().ends_with("sell half?"));
    // Swapped in the settings, and nothing is told again.
    let specs = [specs[1].clone(), specs[0].clone()];
    let (found, ..) = start(&folder, &feed, &specs, &courier, NOW + MINUTE).await;
    assert_eq!(found, ["still_true", "still_true"]);
    assert!(arrived(&mut seen).is_empty());
}

#[test]
fn the_output_names_what_was_found() {
    let clock = || NOW;
    let folder = Folder::new("shown");
    let specs = [spec("AAPL > 350", &["webhook"]), spec("TSLA < 5", &[])];
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let feed = Feed::of("AAPL", "351", NOW);
    let (rows, _) = runtime
        .block_on(check(&feed, &specs, &folder.notes(), false, &clock))
        .unwrap();
    let json = shown(&rows, &Sent::default(), false, OutputFormat::Json).unwrap();
    let json: Value = serde_json::from_str(&json).unwrap();
    let first = &json["alerts"][0];
    assert_eq!(first["result"], "fired");
    assert_eq!(first["price"], "351");
    assert_eq!(first["time"], "2026-12-22T15:04:00Z");
    assert_eq!(json["alerts"][1]["result"], "not_checked");
    assert_eq!(json["alerts"][1]["price"], Value::Null);
    let csv = shown(&rows, &Sent::default(), false, OutputFormat::Csv).unwrap();
    assert_eq!(csv.lines().count(), 3, "{csv}");
    let text = shown(&rows, &Sent::default(), false, OutputFormat::Human).unwrap();
    assert!(text.contains("TSLA < 5    NOT CHECKED: "), "{text}");
}
