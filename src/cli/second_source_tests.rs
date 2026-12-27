//! Prices from an imitation of Massive when Yahoo cannot be reached, as the commands load them. More is in
//! `crates/stockwise-venues/tests/second_source.rs`.

use super::history::{DAY_NS, Loaded, load_frame, now_ns};
use super::references;
use chrono::{DateTime, Datelike, Weekday};
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;
use stockwise_engine::TomlStrategySpec;
use stockwise_types::{InstrumentId, MarketEvent};
use stockwise_vault::Vault;
use stockwise_venues::feeds::massive::oldest_ns;
use stockwise_venues::{
    Backup, BinanceFeed, CoinbaseFeed, KeylessRouter, MassiveFeed, TimeFrame, YahooFeed,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Massive without dividends. Every weekday of the last two years has one price: 50 on Monday and one
/// more each day, up to 54 on Friday.
async fn server() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let days = (oldest_ns(now_ns()) / DAY_NS..=now_ns() / DAY_NS).map(|day| day * DAY_NS);
    let rows: Vec<Value> = days
        .filter_map(|midnight| {
            let day = DateTime::from_timestamp_nanos(midnight).weekday();
            let price = 50 + day.num_days_from_monday();
            // 21:00 or 22:00 in New York on the evening before.
            let stamp = (midnight + DAY_NS / 12) / 1_000_000;
            (!matches!(day, Weekday::Sat | Weekday::Sun)).then(
                || json!({ "t": stamp, "o": price, "h": price, "l": price, "c": price, "v": 1000 }),
            )
        })
        .collect();
    let bars = json!({ "status": "OK", "adjusted": true, "results": rows }).to_string();
    let none = json!({ "status": "OK", "results": [] }).to_string();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut head = [0_u8; 4096];
            let read = socket.read(&mut head).await.unwrap_or(0);
            let paid = String::from_utf8_lossy(&head[..read]).contains("dividends");
            let body = if paid { &none } else { &bars };
            let reply = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(reply.as_bytes()).await;
        }
    });
    url
}

/// The feed of `backtest` and `signal check` with a made-up key, while nothing else answers.
pub(super) async fn with_massive(vault_root: &Path) -> KeylessRouter {
    let key = serde_json::from_value(json!({ "api_key": "made-up" })).unwrap();
    let folder = vault_root.join("massive");
    let quick = Duration::from_millis(1);
    let feed = MassiveFeed::with_base_url(&server().await, key, &folder, quick).unwrap();
    // Nothing listens there.
    let gone = "http://127.0.0.1:1";
    KeylessRouter::from_feeds(
        BinanceFeed::with_base_url(gone).unwrap(),
        CoinbaseFeed::with_base_url(gone).unwrap(),
        YahooFeed::with_base_url(gone).unwrap(),
    )
    .with_backup(Backup::with_feed(vault_root, Some(feed)))
}

struct Place(PathBuf, Vault);

impl Place {
    fn new(tag: &str) -> Self {
        let name = format!("stockwise-massive-{tag}-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        let vault = Vault::open(&dir).unwrap();
        Self(dir, vault)
    }

    /// Bars of KO from `from_ns` on, after up to `lead_ns` of earlier ones.
    async fn load(&self, frame: TimeFrame, from_ns: i64, lead_ns: i64) -> anyhow::Result<Loaded> {
        let router = with_massive(&self.0).await;
        let ko: InstrumentId = "KO".parse().unwrap();
        let from = Some(from_ns);
        load_frame(
            None, None, &router, &self.1, &ko, frame, from, None, lead_ns,
        )
        .await
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn weekly_bars_built_from_days_of_massive_name_it() {
    let place = Place::new("weeks");
    let year = now_ns() - 365 * DAY_NS;
    let loaded = place.load(TimeFrame::W1, year, 0).await.unwrap();
    assert!(
        (50..=53).contains(&loaded.bars.len()),
        "{}",
        loaded.bars.len()
    );
    let instead = loaded.instead.expect("the source is named");
    assert_eq!(
        (instead.source.as_str(), instead.symbol.as_str()),
        ("massive", "AUTO:KO")
    );
    // Nothing of it is among Yahoo's prices.
    assert!(place.1.list_segments(None).unwrap().is_empty());
}

#[tokio::test]
async fn a_first_week_that_massive_has_only_in_part_is_left_out() {
    let place = Place::new("part");
    let from = oldest_ns(now_ns()) + 200 * DAY_NS;
    // More days before the test than there are.
    let loaded = place.load(TimeFrame::W1, from, 400 * DAY_NS).await.unwrap();
    assert!(loaded.bars[0].open_ts_ns < from - 180 * DAY_NS);
    let (_, whole) = loaded.bars.split_last().unwrap();
    for week in whole {
        let prices = [week.open, week.high, week.low, week.close].map(|p| p.as_decimal());
        assert_eq!(prices, [dec!(50), dec!(54), dec!(50), dec!(54)], "{week:?}");
        assert_eq!(week.volume, dec!(5000), "{week:?}");
    }
}

#[tokio::test]
async fn a_symbol_that_only_the_rules_look_at_names_massive_too() {
    let place = Place::new("rules");
    let router = with_massive(&place.0).await;
    let ko = place.load(TimeFrame::D1, now_ns() - 200 * DAY_NS, 0).await;
    let events = ko.unwrap().bars.into_iter().map(|mut bar| {
        bar.instrument = "AAPL".parse().unwrap();
        MarketEvent::Bar(bar)
    });
    let events: Vec<_> = events.collect();
    let text =
        "name='a'\nkind='rules'\norder_qty='1'\nentry=['close of KO > 1']\nexit=['close < 1']\n";
    let spec: TomlStrategySpec = toml::from_str(text).unwrap();
    let load = |spec| references::load(spec, &router, &place.1, TimeFrame::D1, &events);
    let ready = load(spec).await.unwrap();
    assert_eq!(ready.instead.len(), 1);
    assert_eq!(ready.instead[0].source, "massive");
    assert!(ready.warnings.contains(&ready.instead[0].text()));
    // So the backtest goes neither to the dashboard nor, with its results, into the list of tests.
    assert!(!ready.may_be_saved(&[]));
    let traded = ready.instead;
    let alone = text.replace("close of KO", "close");
    let ready = load(toml::from_str(&alone).unwrap()).await.unwrap();
    assert!(ready.instead.is_empty() && ready.warnings.is_empty());
    assert!(ready.may_be_saved(&[]) && !ready.may_be_saved(&traded));
}

#[tokio::test]
async fn bars_shorter_than_a_day_never_come_from_massive() {
    let place = Place::new("hours");
    let from = now_ns() - 5 * DAY_NS;
    for frame in [TimeFrame::M1, TimeFrame::H1] {
        let Err(error) = place.load(frame, from, 0).await else {
            panic!("{} gave bars", frame.name());
        };
        assert!(format!("{error:#}").contains("yahoo"), "{error:#}");
    }
    assert!(
        !place.0.join("massive/requests.json").exists(),
        "it was not asked"
    );
}
