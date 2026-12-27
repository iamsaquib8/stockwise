use super::*;
use async_trait::async_trait;
use rust_decimal_macros::dec;
use std::path::PathBuf;
use stockwise_engine::CostModel;
use stockwise_types::{
    Currency, MarketEvent, Money, OrderIntent, OrderType, Qty, SessionState, Side, Tick,
    TimeInForce,
};
use stockwise_venues::{History, VenueError};

/// Has NEW.NS at 100, and its bars from `since_ns` on. Nothing else.
struct Feed {
    since_ns: i64,
}

fn id(symbol: &str) -> InstrumentId {
    symbol.parse().unwrap()
}

fn px(price: rust_decimal::Decimal) -> Price {
    Price::try_new(price).unwrap()
}

fn tick(symbol: &str, ts_ns: i64) -> Tick {
    Tick {
        instrument: id(symbol),
        ts_ns,
        last: px(dec!(100)),
        size: Qty::new(dec!(1)),
        bid: None,
        ask: None,
        session: SessionState::Regular,
    }
}

fn bar(symbol: &str, ts_ns: i64) -> Bar {
    let price = px(dec!(100));
    Bar {
        instrument: id(symbol),
        open_ts_ns: ts_ns,
        close_ts_ns: ts_ns + DAY_NS / 4,
        open: price,
        high: price,
        low: price,
        close: price,
        volume: dec!(1),
    }
}

#[async_trait]
impl MarketFeed for Feed {
    fn id(&self) -> &str {
        "test"
    }

    async fn fetch_quote(&self, asked: &InstrumentId) -> Result<Tick, VenueError> {
        if *asked == id("NEW.NS") {
            return Ok(tick("NEW.NS", now_ns()));
        }
        Err(VenueError::Timeout("test".into()))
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
        _: &InstrumentId,
        _: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<History, VenueError> {
        let first = from_ns.max(self.since_ns);
        let bars = (first <= to_ns).then(|| bar("NEW.NS", first));
        Ok(History {
            bars: bars.into_iter().collect(),
            ..History::default()
        })
    }
}

/// A paper account with 10 OLD.NS, an import with 20 of them, and saved prices.
struct World(PathBuf);

impl World {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("sw-rename-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("holdings")).unwrap();
        let world = Self(dir);
        let mut paper = PaperBackplane::open(&world.paper()).unwrap();
        paper
            .deposit(Money::new(dec!(100000), Currency::INR))
            .unwrap();
        let at_ns = now_ns() - DAY_NS;
        let order = OrderIntent::Submit {
            client_order_id: "a".into(),
            instrument: id("OLD.NS"),
            side: Side::Buy,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Market,
            tif: TimeInForce::Gtc,
        };
        let (free, none) = (CostModel::none(), std::collections::BTreeMap::new());
        let risk = WorkspaceConfig::default().risk;
        paper
            .submit_for_next_price(
                &order,
                px(dec!(100)),
                Currency::INR,
                &free,
                &risk,
                &none,
                at_ns,
            )
            .unwrap();
        let event = MarketEvent::Tick(tick("OLD.NS", at_ns));
        assert_eq!(
            paper.on_market(&event, &risk, &none, at_ns).unwrap().len(),
            1
        );

        world.write(
            "groww.json",
            r#"{"format":1,"broker":"groww","as_of":"2026-12-01","left_out":[],"holdings":[
                {"isin":"INE000A00005","symbol":"OLD.NS","name":"MADE UP","quantity":"20","average_price":"90"},
                {"isin":"INE000B00003","symbol":"KEPT.NS","name":"OTHER","quantity":"1","average_price":"9"}]}"#,
        );
        world.write(
            "groww-trades.json",
            r#"{"format":1,"broker":"groww","trades":[{"id":"1","date":"2026-01-05","time":null,"side":"buy",
                "isin":"INE000A00013","symbol":"OLD.NS","name":"MADE UP","exchange":"NSE","quantity":"20",
                "price":"90","value":"1800","currency":"INR","charges":null}]}"#,
        );
        world.write(
            "symbols.json",
            r#"{"INE000A00005":"OLD.NS","INE000B00003":"KEPT.NS"}"#,
        );
        let vault = Vault::open(&world.vault()).unwrap();
        let bars: Vec<Bar> = (20..40)
            .map(|n| bar("OLD.NS", 20_500 * DAY_NS + n * DAY_NS))
            .collect();
        vault
            .write_bars(&id("OLD.NS"), SegmentKind::Bars1d, &bars)
            .unwrap();
        world
    }

    fn paper(&self) -> PathBuf {
        self.0.join("paper.db")
    }

    fn vault(&self) -> PathBuf {
        self.0.join("vault")
    }

    fn write(&self, name: &str, body: &str) {
        std::fs::write(self.0.join("holdings").join(name), body).unwrap();
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.0.join("holdings").join(name)).unwrap()
    }

    fn saved(&self, symbol: &str) -> usize {
        let vault = Vault::open(&self.vault()).unwrap();
        let bars = vault.read_bars(&id(symbol), SegmentKind::Bars1d, 0, i64::MAX);
        bars.unwrap().len()
    }

    async fn rename(&self, since_ns: i64, [old, new]: [&str; 2], yes: bool) -> Result<Found> {
        let places = Places {
            paper: &self.paper(),
            holdings: &self.0.join("holdings"),
            vault: &self.vault(),
        };
        let cfg = WorkspaceConfig {
            groups: vec![crate::cli::config::WatchGroup {
                name: "mine".into(),
                watch: vec![id("OLD.NS")],
            }],
            ..WorkspaceConfig::default()
        };
        let symbols = [&id(old), &id(new)];
        rename(&Feed { since_ns }, &cfg, &places, symbols, |_| Ok(yes)).await
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn a_new_symbol_reaches_the_account_the_imports_and_the_saved_prices() {
    let world = World::new("all");
    let before = world.read("groww.json");
    let found = world.rename(0, ["OLD.NS", "NEW.NS"], false).await.unwrap();
    assert_eq!(found.booked.len(), 2, "{found:?}");
    assert!(found.booked[0].contains("10 held, 1 fill(s)"), "{found:?}");
    assert!(found.booked[1].contains("20 held, 1 trade(s)"), "{found:?}");
    assert!(found.notes[0].contains("the watchlist"), "{found:?}");
    assert!(!found.renamed && world.read("groww.json") == before);
    assert_eq!(world.saved("OLD.NS"), 20);

    let found = world.rename(0, ["OLD.NS", "NEW.NS"], true).await.unwrap();
    assert!(found.renamed);
    let paper = PaperBackplane::open(&world.paper()).unwrap();
    let held = paper.ledger().position(&id("NSE:NEW")).unwrap();
    assert_eq!(held.net_qty(), dec!(10));
    for file in ["groww.json", "groww-trades.json", "symbols.json"] {
        let text = world.read(file);
        assert!(
            !text.contains("OLD.NS") && text.contains("NEW.NS"),
            "{text}"
        );
    }
    // The ISIN of a trade can differ from that of the holding, after a split.
    let symbols = world.read("symbols.json");
    assert!(symbols.contains("INE000A00013") && symbols.contains("KEPT.NS"));
    // Another company can get the symbol, and its prices must not continue these.
    assert_eq!(world.saved("OLD.NS"), 0);
    assert_eq!(
        std::fs::read_dir(world.vault().join("set-aside"))
            .unwrap()
            .count(),
        1
    );

    let again = world.rename(0, ["OLD.NS", "NEW.NS"], true).await;
    assert!(
        again
            .unwrap_err()
            .to_string()
            .contains("nothing in the paper")
    );
}

#[tokio::test]
async fn saved_prices_stay_when_the_feed_has_none_from_before_the_new_symbol() {
    let world = World::new("short");
    let found = world
        .rename(now_ns(), ["OLD.NS", "NEW.NS"], true)
        .await
        .unwrap();
    assert!(found.renamed);
    assert_eq!(world.saved("OLD.NS"), 20);
    assert!(
        found
            .notes
            .iter()
            .any(|n| n.contains("has no prices of NEW.NS from")),
        "{found:?}"
    );
}

#[tokio::test]
async fn nothing_changes_for_a_wrong_symbol_or_while_a_run_is_on() {
    let world = World::new("refused");
    let before = world.read("groww.json");
    for (old, new) in [
        ("OLD.NS", "TYPO.NS"),
        ("OLD.NS", "NSE:OLD"),
        ("OTHER.NS", "NEW.NS"),
    ] {
        assert!(
            world.rename(0, [old, new], true).await.is_err(),
            "{old} {new}"
        );
    }
    let spec = stockwise_engine::resolve_strategy_spec("sma-cross", Qty::new(dec!(1))).unwrap();
    let spec = spec.with_symbols(&[id("OLD.NS")]);
    let risk = WorkspaceConfig::default().risk;
    let settings = run_log::Settings::of(now_ns(), "sma-cross", None, None, &spec, "1d", risk);
    let on = run_log::RunLog::start(&run_log::dir_beside(&world.paper()), settings).unwrap();
    let refused = world.rename(0, ["OLD.NS", "NEW.NS"], true).await;
    assert!(refused.unwrap_err().to_string().contains("is still on"));
    assert_eq!(world.read("groww.json"), before);
    drop(on);
    assert!(
        world
            .rename(0, ["OLD.NS", "NEW.NS"], true)
            .await
            .unwrap()
            .renamed
    );
}
