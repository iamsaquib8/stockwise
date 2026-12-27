//! Days whose open or close no trade can have had, in answers recorded from Yahoo on 26 December
//! 2026. The days around them are kept.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Mutex;
use stockwise_bus::EventEnvelope;
use stockwise_engine::{
    CostModel, DividendSet, FillModel, FillTiming, ReplayConfig, SplitCheck, Strategy,
    StrategyContext, run_replay,
};
use stockwise_types::{
    Bar, Currency, InstrumentId, MarketEvent, Money, OrderIntent, OrderType, Price, Qty,
    RiskLimits, Side, TimeInForce,
};
use stockwise_vault::{SegmentKind, Vault};
use stockwise_venues::history::{Note, Reporter, day_of, load_bars, load_with_lead, odd_texts};
use stockwise_venues::splits::find;
use stockwise_venues::{MarketFeed, OddBar, YahooFeed};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const D1: SegmentKind = SegmentKind::Bars1d;
/// From 2022 on. The feed pauses between two pages, and an earlier start would only add empty ones.
const ALL: (i64, i64) = (1_640_995_200 * 1_000_000_000, 1_900_000_000 * 1_000_000_000);

fn recorded(symbol: &str) -> Value {
    let all: Value = serde_json::from_str(include_str!("fixtures/yahoo_odd_days.json")).unwrap();
    all[symbol].clone()
}

/// A Yahoo that gives `answer` to every request.
async fn yahoo(answer: &Value) -> YahooFeed {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let body = answer.to_string();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let _ = socket.read(&mut [0_u8; 4096]).await;
            let reply = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(reply.as_bytes()).await;
        }
    });
    YahooFeed::with_base_url(url).unwrap()
}

fn id(raw: &str) -> InstrumentId {
    raw.parse().unwrap()
}

fn days(bars: &[Bar]) -> Vec<String> {
    bars.iter().map(|b| day_of(b.open_ts_ns)).collect()
}

#[derive(Default)]
struct Notes(Mutex<Vec<String>>);

impl Reporter for Notes {
    fn note(&self, note: Note<'_>) {
        let text = match note {
            Note::Stale { error, .. } => format!("stale: {error:#}"),
            Note::Odd { id, odd } => odd_texts(id, odd).join("\n"),
            _ => return,
        };
        self.0.lock().unwrap().push(text);
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let name = format!("stockwise-odd-days-{tag}-{}", std::process::id());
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

/// `(symbol, its odd day, how many other days were recorded)`
const SHARES: [(&str, &str, usize); 3] = [
    ("VOD.L", "2024-05-01", 6),
    ("BARC.L", "2022-03-08", 6),
    ("SHEL.L", "2024-05-01", 6),
];

#[tokio::test]
async fn one_odd_day_does_not_stop_the_others_from_being_saved() {
    for (symbol, odd, others) in SHARES {
        let feed = yahoo(&recorded(symbol)).await;
        let dir = TempDir::new(symbol);
        let vault = Vault::open(&dir.0).unwrap();
        let notes = Notes::default();
        let range = (Some(ALL.0), Some(ALL.1));
        let bars = load_bars(&feed, &vault, &id(symbol), D1, range.0, range.1, &notes)
            .await
            .unwrap();
        assert_eq!(bars.len(), others, "{symbol}");
        assert!(!days(&bars).contains(&odd.to_string()), "{symbol}");
    }
}

const LEFT_OUT: &str = "whose open or close nobody can have traded at, because it is outside the \
                        bar's own low and high";

async fn load(feed: &YahooFeed, vault: &Vault, symbol: &str, notes: &Notes) -> Vec<Bar> {
    let (from, to) = (Some(ALL.0), Some(ALL.1));
    load_bars(feed, vault, &id(symbol), D1, from, to, notes)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_day_is_named_once_and_is_not_in_the_vault() {
    for (symbol, odd, others) in SHARES {
        let feed = yahoo(&recorded(symbol)).await;
        let dir = TempDir::new(&format!("named-{symbol}"));
        let vault = Vault::open(&dir.0).unwrap();
        let notes = Notes::default();
        load(&feed, &vault, symbol, &notes).await;
        let said = std::mem::take(&mut *notes.0.lock().unwrap());
        assert_eq!(
            said,
            [format!("left out bars of AUTO:{symbol} {LEFT_OUT}: {odd}")]
        );
        let saved = vault.read_bars(&id(symbol), D1, ALL.0, ALL.1).unwrap();
        assert_eq!(saved.len(), others);

        // The other prices are what Yahoo gave, in pounds.
        let answer = recorded(symbol);
        let quote = &answer["chart"]["result"][0]["indicators"]["quote"][0];
        let quoted = |column: &str, bar: usize| -> Decimal {
            quote[column][bar].to_string().parse::<Decimal>().unwrap() / dec!(100)
        };
        // The odd day is the fourth.
        for (bar, n) in saved.iter().zip([0, 1, 2, 4, 5, 6]) {
            assert_eq!(bar.open.as_decimal(), quoted("open", n));
            assert_eq!(bar.high.as_decimal(), quoted("high", n));
            assert_eq!(bar.low.as_decimal(), quoted("low", n));
            assert_eq!(bar.close.as_decimal(), quoted("close", n));
        }
    }
}

#[tokio::test]
async fn an_open_that_repeats_the_close_before_is_left_out_also_when_it_is_near() {
    let feed = yahoo(&recorded("CHH.L")).await;
    let page = feed
        .fetch_history(&id("CHH.L"), "1d", ALL.0, ALL.1)
        .await
        .unwrap();
    // The open of each is the close of the day before, 2.6%, 2.4% and 1.8% above its high.
    let odd: Vec<_> = page.odd.iter().map(|o| day_of(o.open_ts_ns)).collect();
    assert_eq!(odd, ["2022-01-28", "2022-02-01", "2022-02-02"]);
    assert!(page.odd.iter().all(|o| o.left_out));
    assert_eq!(page.bars.len(), 5);

    // Only 0.5% above, and still nobody's price. The first day of an answer knows the close before
    // it as well.
    let mut near = recorded("CHH.L");
    let result = &mut near["chart"]["result"][0];
    let before = result["meta"]["chartPreviousClose"].as_f64().unwrap();
    let quote = &mut result["indicators"]["quote"][0];
    quote["high"][2] = json!(1582.0);
    quote["open"][0] = json!(before);
    quote["high"][0] = json!(before * 0.995);
    quote["low"][0] = json!(before * 0.99);
    quote["close"][0] = json!(before * 0.992);
    let feed = yahoo(&near).await;
    let (_, odd) = feed
        .fetch_bars_and_odd(&id("CHH.L"), "1d", 60)
        .await
        .unwrap();
    let left = odd.iter().filter(|o| o.left_out);
    let left: Vec<_> = left.map(|o| o.day.to_string()).collect();
    assert_eq!(left[..2], ["2022-01-26", "2022-01-28"]);
}

#[tokio::test]
async fn a_small_gap_widens_the_range_and_says_so_once() {
    let mut answer = recorded("VOD.L");
    // 0.5% above the high, as an opening auction can be.
    answer["chart"]["result"][0]["indicators"]["quote"][0]["open"][3] = json!(67.86);
    let feed = yahoo(&answer).await;
    let dir = TempDir::new("widened");
    let vault = Vault::open(&dir.0).unwrap();
    let notes = Notes::default();
    let bars = load(&feed, &vault, "VOD.L", &notes).await;
    assert_eq!(bars.len(), 7);
    assert_eq!(bars[3].high.as_decimal(), dec!(0.6786));
    assert_eq!(bars[3].low, bars[3].close);
    let said = std::mem::take(&mut *notes.0.lock().unwrap());
    assert_eq!(
        said,
        [
            "widened the range of bars of AUTO:VOD.L by at most 1%, because their open or close is \
             just outside it: 2024-05-01"
        ]
    );
}

#[test]
fn a_day_is_named_as_the_market_names_it() {
    // Sydney opens at 10:00, which is 23:00 UTC the evening before.
    let monday = 1_714_345_200 * 1_000_000_000;
    let odd = OddBar::new(monday, monday + 1, 11 * 3_600, true);
    assert_eq!(day_of(monday), "2024-04-28");
    assert_eq!(odd.day.to_string(), "2024-04-29");
}

#[tokio::test]
async fn an_answer_in_which_no_day_fits_is_still_refused() {
    let mut answer = recorded("VOD.L");
    let result = &mut answer["chart"]["result"][0];
    let first = result["timestamp"][0].as_i64().unwrap();
    result["timestamp"] = (0..20).map(|day| json!(first + day * 86_400)).collect();
    // Opens in pence and the rest in pounds.
    for (column, price) in [
        ("open", 6900),
        ("high", 70),
        ("low", 68),
        ("close", 69),
        ("volume", 1),
    ] {
        result["indicators"]["quote"][0][column] = json!(vec![price; 20]);
    }
    let feed = yahoo(&answer).await;
    let refused = feed.fetch_history(&id("VOD.L"), "1d", ALL.0, ALL.1).await;
    let error = refused.unwrap_err().to_string();
    assert!(error.contains("all 20 bars"), "{error}");
}

#[tokio::test]
async fn a_day_with_a_price_of_zero_does_not_stop_the_others() {
    let mut answer = recorded("SHEL.L");
    answer["chart"]["result"][0]["indicators"]["quote"][0]["open"][1] = json!(0);
    let feed = yahoo(&answer).await;
    let page = feed
        .fetch_history(&id("SHEL.L"), "1d", ALL.0, ALL.1)
        .await
        .unwrap();
    assert_eq!(page.bars.len(), 5);
    assert_eq!(page.odd.len(), 2);
}

/// Buys one share on the third bar.
struct BuyOnThird(usize);

impl Strategy for BuyOnThird {
    fn name(&self) -> &str {
        "buy-on-third"
    }

    fn on_event(
        &mut self,
        env: &EventEnvelope<MarketEvent>,
        _: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        self.0 += 1;
        if self.0 != 3 {
            return Vec::new();
        }
        vec![OrderIntent::Submit {
            client_order_id: "one".into(),
            instrument: env.payload.instrument().clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(1)),
            order_type: OrderType::Market,
            tif: TimeInForce::Gtc,
        }]
    }
}

#[tokio::test]
async fn a_backtest_fills_on_the_next_day_somebody_could_trade() {
    // (symbol, open of the odd day as Yahoo gives it, open of the day after it)
    for (symbol, never, next) in [
        ("VOD.L", dec!(0.693), dec!(0.675)),
        ("BARC.L", dec!(1.479), dec!(1.592)),
        ("SHEL.L", dec!(28.750), dec!(28.680)),
    ] {
        let feed = yahoo(&recorded(symbol)).await;
        let dir = TempDir::new(&format!("fills-{symbol}"));
        let vault = Vault::open(&dir.0).unwrap();
        let bars = load(&feed, &vault, symbol, &Notes::default()).await;
        let events: Vec<_> = bars.iter().cloned().map(MarketEvent::Bar).collect();
        let cfg = ReplayConfig {
            initial_cash: Money::new(dec!(100_000), Currency::GBP),
            cost_model: CostModel::none(),
            risk_limits: RiskLimits {
                max_order_notional: dec!(50_000),
                max_position_weight_pct: dec!(100),
                max_daily_loss: dec!(10_000),
                kill_switch_armed: false,
            },
            allow_short: false,
            fill_timing: FillTiming::NextOpen,
            fill_model: FillModel::Fixed,
            dividends: DividendSet::default(),
        };
        // Decided at the close before the odd day.
        let fills = run_replay(&mut BuyOnThird(0), &events, &cfg).unwrap().fills;
        assert_eq!(fills.len(), 1, "{symbol}");
        let price = fills[0].fill_price.as_decimal().round_dp(3);
        assert_ne!(price, never, "{symbol}");
        assert_eq!(price, next, "{symbol}");
        let bar = bars
            .iter()
            .find(|b| b.open_ts_ns == fills[0].ts_ns)
            .unwrap();
        assert!(
            (bar.low..=bar.high).contains(&fills[0].fill_price),
            "{symbol}"
        );
    }
}

#[tokio::test]
async fn an_open_near_the_close_before_is_a_price_of_its_own() {
    let mut answer = recorded("VOD.L");
    let quote = &mut answer["chart"]["result"][0]["indicators"]["quote"][0];
    // The day before closes at 500, and this one opens a hair above its high.
    quote["close"][2] = json!(500.0);
    quote["high"][2] = json!(500.0);
    for (column, price) in [
        ("open", 500.02),
        ("high", 500.01),
        ("low", 499.8),
        ("close", 499.9),
    ] {
        quote[column][3] = json!(price);
    }
    let feed = yahoo(&answer).await;
    let page = feed
        .fetch_history(&id("VOD.L"), "1d", ALL.0, ALL.1)
        .await
        .unwrap();
    assert_eq!(page.bars.len(), 7);
    assert_eq!(page.odd.len(), 1);
    assert!(!page.odd[0].left_out);
}

#[tokio::test]
async fn a_saved_day_that_gets_a_wider_range_later_is_named() {
    let dir = TempDir::new("corrected");
    let vault = Vault::open(&dir.0).unwrap();
    let mut answer = recorded("VOD.L");
    let quote = "/chart/result/0/indicators/quote/0";
    // First without 7 May, and with a usual 3 May.
    let mut first = answer.clone();
    for column in ["open", "high", "low", "close"] {
        first.pointer_mut(quote).unwrap()[column][6] = Value::Null;
    }
    let notes = Notes::default();
    let third_of_may = 1_714_780_799 * 1_000_000_000;
    let symbol = id("VOD.L");
    load_bars(
        &yahoo(&first).await,
        &vault,
        &symbol,
        D1,
        Some(ALL.0),
        Some(third_of_may),
        &notes,
    )
    .await
    .unwrap();
    notes.0.lock().unwrap().clear();
    // Then Yahoo corrects the close of 3 May to 0.3% above the high of 68.76.
    answer.pointer_mut(quote).unwrap()["close"][5] = json!(69.0);
    load(&yahoo(&answer).await, &vault, "VOD.L", &notes).await;
    let said = notes.0.lock().unwrap().join("\n");
    assert!(
        said.contains("widened") && said.ends_with("2024-05-03"),
        "{said}"
    );
}

#[tokio::test]
async fn a_day_is_named_once_when_earlier_bars_are_loaded_for_a_strategy() {
    let feed = yahoo(&recorded("VOD.L")).await;
    let dir = TempDir::new("lead");
    let vault = Vault::open(&dir.0).unwrap();
    let notes = Notes::default();
    // 29 April 2024.
    let range = (Some(1_714_348_800 * 1_000_000_000), Some(ALL.1));
    let lead = 10 * 86_400 * 1_000_000_000;
    let bars = load_with_lead(&feed, &vault, &id("VOD.L"), D1, range, lead, &notes)
        .await
        .unwrap();
    assert_eq!(bars.len(), 6);
    let said = notes.0.lock().unwrap();
    assert_eq!(said.len(), 1, "{said:?}");
}

/// Yahoo's range of the odd day is ten times too low, so the price seen that day is ten times above it.
#[tokio::test]
async fn an_odd_day_is_no_split_and_no_restatement() {
    let mut answer = recorded("VOD.L");
    let quote = &mut answer["chart"]["result"][0]["indicators"]["quote"][0];
    for column in ["high", "low", "close"] {
        quote[column][3] = json!(6.75);
    }
    let odd_ns = answer["chart"]["result"][0]["timestamp"][3]
        .as_i64()
        .unwrap()
        * 1_000_000_000;
    let feed = yahoo(&answer).await;
    let seen = Price::try_new(dec!(0.6932)).unwrap();
    let check = |seen_ns| SplitCheck {
        instrument: id("VOD.L"),
        since_ns: odd_ns - 86_400 * 1_000_000_000,
        seen: Some((seen, seen_ns)),
        looked: None,
    };
    let mut notes = Vec::new();
    let found = find(&feed, &[check(odd_ns)], |_| None, ALL.1, &mut notes).await;
    assert!(
        found.splits.is_empty() && found.restated.is_empty(),
        "{found:?}"
    );
    // Its orders go on, and the user knows that nothing was compared.
    assert!(
        found.unsure.is_empty() && found.looked_up.len() == 1,
        "{found:?}"
    );
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].contains("VOD.L on 2024-05-01 were left out"),
        "{notes:?}"
    );
    assert!(notes[0].contains("would not be noticed"), "{notes:?}");

    // A price of the day after is compared as always.
    notes.clear();
    let next = check(odd_ns + 86_400 * 1_000_000_000);
    find(&feed, &[next], |_| None, ALL.1, &mut notes).await;
    assert!(notes.is_empty(), "{notes:?}");
}

/// Yahoo sends both in one answer.
#[tokio::test]
async fn a_split_and_an_odd_day_come_from_the_same_answer() {
    let mut answer = recorded("VOD.L");
    let result = &mut answer["chart"]["result"][0];
    let ex = result["timestamp"][5].clone();
    result["events"] = json!({ "splits": { "1": {
        "date": ex, "numerator": 5.0, "denominator": 1.0, "splitRatio": "5:1"
    } } });
    let feed = yahoo(&answer).await;
    let page = feed
        .fetch_history(&id("VOD.L"), "1d", ALL.0, ALL.1)
        .await
        .unwrap();
    assert_eq!(
        (page.splits.len(), page.odd.len(), page.bars.len()),
        (1, 1, 6)
    );
}
