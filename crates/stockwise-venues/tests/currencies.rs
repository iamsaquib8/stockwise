//! Listings whose currency only the price feed knows, against answers recorded from Yahoo on 24
//! December 2026: every price that leaves the feed is in the main currency.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use stockwise_types::{Bar, InstrumentId, MarketEvent, Price, QuoteUnit, Tick};
use stockwise_vault::{SegmentKind, Vault};
use stockwise_venues::history::{Note, Reporter, load_bars, load_with_lead, sync};
use stockwise_venues::{
    BinanceFeed, CoinbaseFeed, KeylessRouter, LiveConfig, LiveFeed, MarketFeed, VenueError,
    YahooFeed, with_currency,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const SECOND_NS: i64 = 1_000_000_000;
const DAY_NS: i64 = 86_400 * SECOND_NS;
const D1: SegmentKind = SegmentKind::Bars1d;

fn recorded(symbol: &str) -> Value {
    let all: Value = serde_json::from_str(include_str!("fixtures/yahoo_listings.json")).unwrap();
    all[symbol].clone()
}

/// A router whose Yahoo answers with what `answers` holds for the ticker in the path.
async fn router(answers: Arc<Mutex<Vec<(String, Value)>>>) -> KeylessRouter {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = [0_u8; 4096];
            let n = socket.read(&mut buf).await.unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..n]).into_owned();
            let path = request.split_whitespace().nth(1).unwrap_or("");
            let ticker = path.split(['/', '?']).nth(4).unwrap_or("").to_string();
            let found = {
                let answers = answers.lock().unwrap();
                let found = answers.iter().find(|(symbol, _)| *symbol == ticker);
                found.map(|(_, answer)| answer.to_string())
            };
            let (status, body) = match found {
                Some(body) => ("200 OK", body),
                None => ("404 Not Found", r#"{"chart":{"result":null}}"#.to_string()),
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(reply.as_bytes()).await;
        }
    });
    KeylessRouter::from_feeds(
        BinanceFeed::with_base_url(&url).unwrap(),
        CoinbaseFeed::with_base_url(&url).unwrap(),
        YahooFeed::with_base_url(&url).unwrap(),
    )
}

async fn yahoo(symbols: &[&str]) -> KeylessRouter {
    let answers = symbols
        .iter()
        .map(|s| ((*s).to_string(), recorded(s)))
        .collect();
    router(Arc::new(Mutex::new(answers))).await
}

fn id(raw: &str) -> InstrumentId {
    raw.parse().unwrap()
}

fn code(id: &InstrumentId) -> Option<String> {
    Some(id.quote_currency().ok()?.code().to_string())
}

#[tokio::test]
async fn each_exchange_is_quoted_in_its_main_currency() {
    let cases = [
        ("VOD.L", "LON:VOD", "GBP", dec!(1.267), dec!(1.2025)),
        ("VWRL.L", "LSE:VWRL", "GBP", dec!(137.35), dec!(130.93)),
        ("CSPX.L", "CSPX.L", "USD", dec!(792.88), dec!(746.16)),
        ("MC.PA", "EPA:MC", "EUR", dec!(372.3), dec!(362.95)),
        ("ASML.AS", "AMS:ASML", "EUR", dec!(1262.2), dec!(1299)),
        ("KBC.BR", "EBR:KBC", "EUR", dec!(106.4), dec!(102.2)),
        ("VOLV-B.ST", "STO:VOLV-B", "SEK", dec!(353.2), dec!(330.3)),
        ("NESN.SW", "SWX:NESN", "CHF", dec!(86.81), dec!(84.5)),
        ("D05.SI", "SGX:D05", "SGD", dec!(60.84), dec!(60.8)),
        ("NPN.JO", "NPN.JO", "ZAR", dec!(734.28), dec!(858.212)),
        ("TEVA.TA", "TEVA.TA", "ILS", dec!(136.5), dec!(131.3)),
    ];
    let symbols: Vec<&str> = cases.iter().map(|c| c.0).collect();
    let feed = yahoo(&symbols).await;
    for (symbol, name, currency, last, prev) in cases {
        for raw in [symbol, name] {
            let asked = id(raw);
            assert_eq!(code(&asked), None, "{raw} does not say it by itself");
            let (tick, close) = feed.fetch_quote_with_prev_close(&asked).await.unwrap();
            assert_eq!(tick.last.as_decimal(), last, "{raw}");
            assert_eq!(close.unwrap().as_decimal(), prev, "{raw}");
            assert_eq!(code(&tick.instrument).as_deref(), Some(currency), "{raw}");
            // It keeps the name it was asked for by.
            assert_eq!(tick.instrument.to_string(), asked.to_string());
            let known = with_currency(&feed, &asked).await.unwrap();
            assert_eq!(code(&known).as_deref(), Some(currency), "{raw}");
            for bar in feed.fetch_bars(&asked, "1d", 5).await.unwrap() {
                // Within a tenth of the last price: never 100 times as much. Naspers was split and
                // its answer goes back two years.
                let ratio = bar.close.as_decimal() / last;
                assert!(ratio > dec!(0.6) && ratio < dec!(1.7), "{raw}: {ratio}");
                assert_eq!(code(&bar.instrument).as_deref(), Some(currency));
            }
        }
    }
}

#[tokio::test]
async fn dividends_are_in_the_currency_of_the_price_whatever_the_company_declared() {
    // HSBC declares dollars and Yahoo gives pence; Naspers pays in rand and is quoted in cents.
    let feed = yahoo(&["HSBA.L", "NPN.JO", "IEUX.L", "VWRL.L"]).await;
    for (symbol, count, first) in [
        ("HSBA.L", 4, dec!(0.333016)),
        ("NPN.JO", 2, dec!(5.08)),
        ("IEUX.L", 1, dec!(0.112717)),
        ("VWRL.L", 1, dec!(0.467722)),
    ] {
        let all = (0, 1_900_000_000 * SECOND_NS);
        let (_, paid) = feed
            .fetch_history_between(&id(symbol), "1d", all.0, all.1)
            .await
            .unwrap();
        assert_eq!(paid.len(), count, "{symbol}");
        assert_eq!(paid[0].amount, first, "{symbol}");
        assert!(code(&paid[0].instrument).is_some());
    }
}

#[tokio::test]
async fn a_currency_that_is_missing_or_not_known_is_never_guessed() {
    let mut silent = recorded("VOD.L");
    let meta = silent.pointer_mut("/chart/result/0/meta").unwrap();
    meta.as_object_mut().unwrap().remove("currency");
    let mut odd = recorded("VOD.L");
    odd["chart"]["result"][0]["meta"]["currency"] = json!("GBq");
    let mut index = recorded("VOD.L");
    index["chart"]["result"][0]["meta"]["instrumentType"] = json!("INDEX");
    index["chart"]["result"][0]["meta"]["symbol"] = json!("^J203.JO");
    let mut share = recorded("VOD.L");
    share["chart"]["result"][0]["meta"]
        .as_object_mut()
        .unwrap()
        .remove("currency");
    let answers = vec![
        ("VOD.L".to_string(), silent),
        ("BP.L".to_string(), odd.clone()),
        ("SAP.DE".to_string(), odd),
        ("%5EJ203.JO".to_string(), index),
        ("AAPL".to_string(), share),
    ];
    let feed = router(Arc::new(Mutex::new(answers))).await;
    let error = async |raw: &str| feed.fetch_quote(&id(raw)).await.unwrap_err().to_string();
    assert!(error("VOD.L").await.contains("which currency"));
    assert!(error("BP.L").await.contains("`GBq`"));
    assert!(error("SAP.DE").await.contains("`GBq`"));
    assert!(feed.fetch_bars(&id("VOD.L"), "1d", 5).await.is_err());
    // An index is in points, and a US ticker says it is in dollars.
    let points = feed.fetch_quote(&id("^J203.JO")).await.unwrap();
    assert_eq!(points.last.as_decimal(), dec!(126.7));
    assert_eq!(code(&points.instrument), None);
    let dollars = feed.fetch_quote(&id("AAPL")).await.unwrap();
    assert_eq!(code(&dollars.instrument).as_deref(), Some("USD"));
}

#[tokio::test]
async fn a_live_feed_polls_a_share_in_pence_and_gives_pounds() {
    let feed = Arc::new(yahoo(&["VOD.L"]).await);
    let nowhere = || "ws://127.0.0.1:1".to_string();
    let config = LiveConfig {
        yahoo_url: nowhere(),
        binance_url: nowhere(),
        coinbase_url: nowhere(),
        ..LiveConfig::default()
    };
    let (live, mut events) = LiveFeed::start(&[id("LON:VOD")], feed, config);
    let event = tokio::time::timeout(Duration::from_secs(10), events.recv());
    let Ok(Some(MarketEvent::Tick(tick))) = event.await else {
        panic!("no price");
    };
    assert_eq!(tick.last.as_decimal(), dec!(1.267));
    assert_eq!(code(&tick.instrument).as_deref(), Some("GBP"));
    assert!(live.take_warnings().is_empty());
}

#[derive(Default)]
struct Notes(Mutex<Vec<String>>);

impl Reporter for Notes {
    fn note(&self, note: Note<'_>) {
        let text = match note {
            Note::Rewritten { .. } => "rewritten".into(),
            Note::Stale { error, .. } => format!("stale: {error:#}"),
            _ => return,
        };
        self.0.lock().unwrap().push(text);
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let name = format!("stockwise-currencies-{tag}-{}", std::process::id());
        let dir = Self(std::env::temp_dir().join(name));
        let _ = std::fs::remove_dir_all(&dir.0);
        dir
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn closes(bars: &[Bar]) -> Vec<Decimal> {
    bars.iter().map(|b| b.close.as_decimal()).collect()
}

/// The recorded closes of JD Sports around its split of five for one on 30 November 2021.
fn jd_closes() -> (Vec<i64>, Vec<Decimal>) {
    let answer = recorded("JD.L");
    let result = &answer["chart"]["result"][0];
    let opens = result["timestamp"].as_array().unwrap();
    let quoted = result["indicators"]["quote"][0]["close"]
        .as_array()
        .unwrap();
    (
        opens
            .iter()
            .map(|t| t.as_i64().unwrap() * SECOND_NS)
            .collect(),
        quoted
            .iter()
            .map(|c| c.to_string().parse::<Decimal>().unwrap())
            .collect(),
    )
}

#[tokio::test]
async fn a_split_of_a_share_in_pence_replaces_the_saved_prices() {
    let dir = TempDir::new("split");
    let vault = Vault::open(&dir.0).unwrap();
    let feed = yahoo(&["JD.L"]).await;
    let (opens, quoted) = jd_closes();
    let jd = with_currency(&feed, &id("JD.L")).await.unwrap();
    // The first three days as they were saved before the split, in pounds.
    let before: Vec<Bar> = opens
        .iter()
        .zip(&quoted)
        .take(3)
        .map(|(open_ts_ns, pence)| {
            let price = Price::try_new(pence * dec!(0.05)).unwrap();
            Bar {
                instrument: jd.clone(),
                open_ts_ns: *open_ts_ns,
                close_ts_ns: open_ts_ns + DAY_NS / 3,
                open: price,
                high: price,
                low: price,
                close: price,
                volume: dec!(1),
            }
        })
        .collect();
    vault.write_bars(&jd, D1, &before).unwrap();
    assert_eq!(before[0].close.as_decimal().round_dp(2), dec!(11.36));

    let notes = Notes::default();
    let (from, to) = (opens[0], opens[opens.len() - 1]);
    let synced = sync(&feed, &vault, &id("LON:JD"), D1, from, to, &notes)
        .await
        .unwrap();
    assert!(synced.redownloaded);
    assert_eq!(*notes.0.lock().unwrap(), ["rewritten"]);
    let bars = vault.read_bars(&id("JD.L"), D1, from, to).unwrap();
    let want: Vec<Decimal> = quoted.iter().map(|c| c / dec!(100)).collect();
    assert_eq!(closes(&bars), want);
}

#[tokio::test]
async fn a_changed_currency_is_reported_and_the_saved_prices_stay() {
    let dir = TempDir::new("changed");
    let vault = Vault::open(&dir.0).unwrap();
    let answers = Arc::new(Mutex::new(vec![("JD.L".to_string(), recorded("JD.L"))]));
    let feed = router(Arc::clone(&answers)).await;
    let (opens, quoted) = jd_closes();
    let (from, to) = (Some(opens[0]), Some(opens[opens.len() - 1]));
    let notes = Notes::default();
    let jd = id("JD.L");
    let first = load_bars(&feed, &vault, &jd, D1, from, to, &notes)
        .await
        .unwrap();
    assert_eq!(first.len(), quoted.len());
    assert_eq!(first[0].close.as_decimal(), quoted[0] / dec!(100));
    assert_eq!(code(&first[0].instrument).as_deref(), Some("GBP"));

    answers.lock().unwrap()[0].1["chart"]["result"][0]["meta"]["currency"] = json!("USD");
    // An earlier start makes it ask again.
    let earlier = Some(opens[0] - 5 * DAY_NS);
    let again = load_bars(&feed, &vault, &jd, D1, earlier, to, &notes)
        .await
        .unwrap();
    assert_eq!(closes(&again), closes(&first));
    let said = notes.0.lock().unwrap().join("\n");
    assert!(
        said.starts_with("stale") && said.contains("GBp (pence)") && said.contains("USD"),
        "{said}"
    );

    // Accepted by the user: the old prices are set aside, and the new ones are downloaded.
    let copy = TempDir::new("accepted");
    let accepted = Vault::open(&copy.0).unwrap();
    accepted
        .write_bars(&first[0].instrument, D1, &first)
        .unwrap();
    let dollars = with_currency(&feed, &jd).await.unwrap();
    let aside = accepted.set_aside_changed(&dollars).unwrap().unwrap();
    assert!(aside.join("bars_1d").exists());
    let fresh = load_bars(&feed, &accepted, &jd, D1, from, to, &Notes::default())
        .await
        .unwrap();
    assert_eq!(closes(&fresh), quoted);
    assert_eq!(code(&fresh[0].instrument).as_deref(), Some("USD"));

    // The same numbers as before, now called pounds: 100 times too much, and no split.
    notes.0.lock().unwrap().clear();
    answers.lock().unwrap()[0].1["chart"]["result"][0]["meta"]["currency"] = json!("GBP");
    let again = load_bars(&feed, &vault, &jd, D1, earlier, to, &notes)
        .await
        .unwrap();
    assert_eq!(closes(&again), closes(&first));
    let said = notes.0.lock().unwrap().join("\n");
    assert!(
        said.contains("another unit") && said.contains("kept"),
        "{said}"
    );

    // Nothing answers any more: what is saved still says what it is in.
    answers.lock().unwrap().clear();
    let offline = load_bars(&feed, &vault, &id("LON:JD"), D1, from, to, &notes)
        .await
        .unwrap();
    assert_eq!(closes(&offline), closes(&first));
    // Without anything saved there is no currency, and no backtest.
    let none = load_bars(&feed, &vault, &id("VOD.L"), D1, from, to, &notes).await;
    assert!(format!("{:#}", none.unwrap_err()).contains("currency of AUTO:VOD.L is not known"));
}

/// The recorded answer has no close for 23 December: Yahoo had not published it that night.
#[tokio::test]
async fn a_day_without_an_official_close_and_the_days_before_a_test_are_in_pounds() {
    let feed = yahoo(&["VOD.L"]).await;
    let vod = id("LON:VOD");
    let all = (0, 1_900_000_000 * SECOND_NS);
    let page = feed.fetch_history(&vod, "1d", all.0, all.1).await.unwrap();
    let last = page.unofficial.expect("a day without a close");
    assert_eq!(last.close.as_decimal(), dec!(1.267));
    assert!(last.high.as_decimal() < dec!(1.3) && last.low.as_decimal() > dec!(1.2));
    assert_eq!(code(&last.instrument).as_deref(), Some("GBP"));
    assert!(page.hours.is_some());

    let dir = TempDir::new("lead");
    let vault = Vault::open(&dir.0).unwrap();
    // The test starts on the third day; the two before it get a strategy ready.
    let from = page.bars[2].open_ts_ns;
    let range = (Some(from), Some(last.close_ts_ns));
    let bars = load_with_lead(
        &feed,
        &vault,
        &vod,
        D1,
        range,
        10 * DAY_NS,
        &Notes::default(),
    )
    .await
    .unwrap();
    // The recorded closes as JSON reads them, in pounds, and then the last price of the day.
    let answer = recorded("VOD.L");
    let quoted = answer["chart"]["result"][0]["indicators"]["quote"][0]["close"].as_array();
    let read = quoted.unwrap().iter().filter(|close| close.is_number());
    let mut want: Vec<Decimal> = read
        .map(|close| close.to_string().parse::<Decimal>().unwrap() / dec!(100))
        .collect();
    want.push(dec!(1.267));
    assert_eq!(want.len(), 5);
    assert_eq!(closes(&bars), want);
    assert!(
        bars.iter()
            .all(|b| code(&b.instrument).as_deref() == Some("GBP"))
    );
    // The last one is not saved.
    assert_eq!(vault.read_bars(&vod, D1, all.0, all.1).unwrap().len(), 4);
}

#[tokio::test]
async fn a_day_without_an_official_close_never_joins_prices_in_another_unit() {
    // An answer with nothing but that day.
    let only_last = |currency: &str| {
        let mut answer = recorded("VOD.L");
        let result = &mut answer["chart"]["result"][0];
        result["meta"]["currency"] = json!(currency);
        let days = result["timestamp"].as_array().unwrap().len();
        for column in ["open", "high", "low", "close", "volume"] {
            for day in 0..days - 1 {
                result["indicators"]["quote"][0][column][day] = Value::Null;
            }
        }
        answer
    };
    for (now, reported) in [
        ("GBp", None),
        ("GBP", None),
        ("USD", Some("now quotes it in USD")),
    ] {
        let dir = TempDir::new(&format!("late-{now}"));
        let vault = Vault::open(&dir.0).unwrap();
        let first = yahoo(&["VOD.L"]).await;
        let range = (Some(1_790_000_000 * SECOND_NS), None);
        let vod = id("VOD.L");
        sync(
            &first,
            &vault,
            &vod,
            D1,
            1_797_600_000 * SECOND_NS,
            1_797_900_000 * SECOND_NS,
            &Notes::default(),
        )
        .await
        .unwrap();
        let answers = vec![("VOD.L".to_string(), only_last(now))];
        let feed = router(Arc::new(Mutex::new(answers))).await;
        let notes = Notes::default();
        let bars = load_bars(&feed, &vault, &vod, D1, range.0, range.1, &notes)
            .await
            .unwrap();
        assert!(!bars.is_empty());
        assert!(
            closes(&bars).iter().all(|c| *c < dec!(1.3)),
            "{now}: {bars:?}"
        );
        let joined = bars.last().unwrap().close.as_decimal() == dec!(1.267);
        assert_eq!(joined, now == "GBp", "{now}");
        let said = notes.0.lock().unwrap().join("\n");
        assert!(reported.is_none_or(|text| said.contains(text)), "{said}");
    }
}

/// A feed that answers each request for history with the next of its pages, and then with the last.
struct Pages(Mutex<Vec<Vec<Bar>>>);

#[async_trait::async_trait]
impl MarketFeed for Pages {
    fn id(&self) -> &str {
        "pages"
    }

    async fn fetch_quote(&self, id: &InstrumentId) -> Result<Tick, VenueError> {
        Err(VenueError::NotFound(id.to_string()))
    }

    async fn fetch_bars(
        &self,
        id: &InstrumentId,
        _: &str,
        _: usize,
    ) -> Result<Vec<Bar>, VenueError> {
        Err(VenueError::NotFound(id.to_string()))
    }

    async fn fetch_bars_between(
        &self,
        _: &InstrumentId,
        _: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<Vec<Bar>, VenueError> {
        let mut pages = self.0.lock().unwrap();
        let mut page = if pages.len() > 1 {
            pages.remove(0)
        } else {
            pages[0].clone()
        };
        page.retain(|b| (from_ns..=to_ns).contains(&b.open_ts_ns));
        Ok(page)
    }
}

/// Daily bars of `VOD.L` from `first` on, in the main currency of `unit`.
fn vod_days(unit: &str, first: i64, closes: &[Decimal]) -> Vec<Bar> {
    let vod = id("VOD.L").with_unit(QuoteUnit::from_feed(unit).unwrap());
    let days = (first..).zip(closes);
    days.map(|(day, close)| {
        let price = Price::try_new(*close).unwrap();
        Bar {
            instrument: vod.clone(),
            open_ts_ns: day * DAY_NS,
            close_ts_ns: day * DAY_NS + DAY_NS / 3,
            open: price,
            high: price,
            low: price,
            close: price,
            volume: dec!(1),
        }
    })
    .collect()
}

#[tokio::test]
async fn a_new_label_on_the_same_numbers_is_noticed_next_to_a_single_saved_bar() {
    // 126.7 pence, then the feed calls the same numbers pounds, and then it really gives pounds.
    for (tag, scale, saved) in [("same", dec!(100), 1), ("pounds", dec!(1), 6)] {
        let dir = TempDir::new(&format!("one-{tag}"));
        let vault = Vault::open(&dir.0).unwrap();
        let old = vod_days("GBp", 20_000, &[dec!(1.267)]);
        vault.write_bars(&old[0].instrument, D1, &old).unwrap();
        vault
            .add_coverage(&id("VOD.L"), D1, 20_000 * DAY_NS, 20_001 * DAY_NS)
            .unwrap();
        let new = [
            dec!(1.267),
            dec!(1.27),
            dec!(1.28),
            dec!(1.26),
            dec!(1.25),
            dec!(1.29),
        ];
        let page = vod_days("GBP", 20_000, &new.map(|close| close * scale));
        let feed = Pages(Mutex::new(vec![page]));
        let (from, to) = (20_000 * DAY_NS, 20_010 * DAY_NS);
        let synced = sync(&feed, &vault, &id("VOD.L"), D1, from, to, &Notes::default()).await;
        assert_eq!(synced.is_ok(), saved > 1, "{tag}: {:?}", synced.err());
        let bars = vault.read_bars(&id("VOD.L"), D1, 0, i64::MAX).unwrap();
        assert_eq!(closes(&bars), new[..saved], "{tag}");
    }
}

#[tokio::test]
async fn a_label_that_changes_while_a_split_is_downloaded_replaces_nothing() {
    let old = [dec!(2), dec!(2.02), dec!(2.04), dec!(2.06), dec!(2.08)];
    let halved = old.map(|close| close / dec!(2));
    let split = vod_days("GBp", 20_000, &halved);
    let same_numbers = vod_days("GBP", 20_000, &halved.map(|close| close * dec!(100)));
    let mut mixed = split.clone();
    mixed.splice(3.., vod_days("USD", 20_003, &halved[3..]));
    for (tag, again) in [("pounds", same_numbers), ("mixed", mixed)] {
        let dir = TempDir::new(&format!("split-{tag}"));
        let vault = Vault::open(&dir.0).unwrap();
        let saved = vod_days("GBp", 20_000, &old);
        vault.write_bars(&saved[0].instrument, D1, &saved).unwrap();
        // The first page shows the split, and the download of everything that follows is relabelled.
        let feed = Pages(Mutex::new(vec![split.clone(), again]));
        let (from, to) = (20_000 * DAY_NS, 20_010 * DAY_NS);
        let synced = sync(&feed, &vault, &id("VOD.L"), D1, from, to, &Notes::default()).await;
        assert!(synced.is_err(), "{tag}");
        let bars = vault.read_bars(&id("VOD.L"), D1, 0, i64::MAX).unwrap();
        assert_eq!(closes(&bars), old, "{tag}");
    }
}
