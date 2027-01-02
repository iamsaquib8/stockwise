use super::*;
use async_trait::async_trait;
use rust_decimal_macros::dec;
use std::collections::BTreeMap;
use std::path::PathBuf;
use stockwise_engine::CostModel;
use stockwise_types::{
    Bar, Currency, MarketEvent, Money, OrderIntent, OrderType, Qty, SessionState, Side, Tick,
    TimeInForce,
};
use stockwise_venues::{History, VenueError};

/// Has NEW.NS at 100, and its bars from `since_ns` on. With `reused`, OLD.NS has a price as well.
struct Feed {
    since_ns: i64,
    reused: bool,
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
        if *asked == id("NEWCO") {
            return Ok(tick("NEWCO", now_ns()));
        }
        if self.reused && *asked == id("OLD.NS") {
            return Ok(tick("OLD.NS", now_ns()));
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

/// Buys 10 once a price comes.
fn order(paper: &mut PaperBackplane, symbol: &str, client_order_id: &str, at_ns: i64) {
    let order = OrderIntent::Submit {
        client_order_id: client_order_id.into(),
        instrument: id(symbol),
        side: Side::Buy,
        qty: Qty::new(dec!(10)),
        order_type: OrderType::Market,
        tif: TimeInForce::Gtc,
    };
    let (price, risk) = (px(dec!(100)), WorkspaceConfig::default().risk);
    let (free, marks) = (CostModel::none(), BTreeMap::from([(id("OLD.NS"), price)]));
    paper
        .submit_for_next_price(&order, price, Currency::INR, &free, &risk, &marks, at_ns)
        .unwrap();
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
        order(&mut paper, "OLD.NS", "a", at_ns);
        let risk = WorkspaceConfig::default().risk;
        let none = BTreeMap::new();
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

    fn papers(&self) -> Vec<Account> {
        account::all_in(&self.0).unwrap()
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

    /// Every file and what is in it.
    fn files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let (mut all, mut folders) = (BTreeMap::new(), vec![self.0.clone()]);
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                } else {
                    all.insert(path.clone(), std::fs::read(&path).unwrap());
                }
            }
        }
        all
    }

    async fn rename(&self, since_ns: i64, symbols: [&str; 2], yes: bool) -> Result<Found> {
        let feed = Feed {
            since_ns,
            reused: false,
        };
        self.rename_after(&feed, symbols, || yes).await
    }

    async fn rename_after(
        &self,
        feed: &Feed,
        [old, new]: [&str; 2],
        answer: impl FnOnce() -> bool,
    ) -> Result<Found> {
        let places = Places {
            papers: &self.papers(),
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
        rename(feed, &cfg, &places, symbols, |_| Ok(answer())).await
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

#[tokio::test]
async fn holdings_of_a_newer_version_are_refused_and_stay() {
    let world = World::new("newer");
    world.write(
        "groww.json",
        r#"{"format":99,"broker":"groww","as_of":null,"holdings":[],"left_out":[]}"#,
    );
    let before = world.files();
    let refused = world.rename(0, ["OLD.NS", "NEW.NS"], true).await;
    let error = crate::cli::error::json_error(&refused.unwrap_err());
    assert!(error.contains("\"invalid_input\""), "{error}");
    assert!(error.contains("saved by a newer StockWise"), "{error}");
    assert_eq!(world.files(), before);
}

#[tokio::test]
async fn a_no_changes_no_file() {
    let world = World::new("no");
    let dir = run_days::dir_beside(&world.paper());
    let days = run_days::Days::claim(&dir, "sma", &[id("OLD.NS")]).unwrap();
    days.unwrap().note(&id("OLD.NS"), 7, None).unwrap();
    let before = world.files();
    let found = world.rename(0, ["OLD.NS", "NEW.NS"], false).await.unwrap();
    assert!(!found.renamed && !found.booked.is_empty());
    let after = world.files();
    let files = after.keys().chain(before.keys());
    let changed: Vec<_> = files.filter(|f| after.get(*f) != before.get(*f)).collect();
    assert!(changed.is_empty(), "{changed:?}");

    // A yes takes the days along.
    world.rename(0, ["OLD.NS", "NEW.NS"], true).await.unwrap();
    let saved = run_days::look(&dir, "sma").unwrap();
    assert_eq!(saved.shares.len(), 1);
    assert_eq!(saved.shares["AUTO:NEW.NS"].decided_ns, 7);
}

#[tokio::test]
async fn a_change_while_the_question_waits_stops_the_rename() {
    let world = World::new("meanwhile");
    let feed = Feed {
        since_ns: 0,
        reused: true,
    };
    let trade = || {
        let mut paper = PaperBackplane::open(&world.paper()).unwrap();
        order(&mut paper, "OLD.NS", "b", now_ns());
        true
    };
    let symbols = ["OLD.NS", "NEW.NS"];
    let refused = world.rename_after(&feed, symbols, trade).await;
    let refused = refused.unwrap_err().to_string();
    assert!(refused.contains("changed while this waited"), "{refused}");
    assert!(world.read("groww.json").contains("OLD.NS"));

    // A program that decides on the share keeps it, and so does one on the new symbol.
    let dir = run_days::dir_beside(&world.paper());
    for share in symbols {
        let at_work = run_days::Days::claim(&dir, "sma", &[id(share)]).unwrap();
        assert!(at_work.is_some());
        let refused = world.rename(0, symbols, true).await.unwrap_err();
        assert!(refused.to_string().contains("is still on"), "{share}");
    }
    // The old symbol still has a price, perhaps of another company.
    let found = world.rename_after(&feed, symbols, || true).await.unwrap();
    let warned = |n: &String| n.contains("still has a price of OLD.NS");
    assert!(found.notes.iter().any(warned), "{found:?}");
}

#[tokio::test]
async fn a_refusal_changes_nothing_and_a_failure_is_finished_by_the_same_command() {
    let world = World::new("half");
    let dir = run_days::dir_beside(&world.paper());
    for (strategy, share) in [("sma", "OLD.NS"), ("other", "KEPT.NS")] {
        let days = run_days::Days::claim(&dir, strategy, &[id(share)]).unwrap();
        days.unwrap().note(&id(share), 7, None).unwrap();
    }
    let texts = || -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = world.files();
        // Locks are empty, and the helper files of the account come and go.
        files.retain(|path, _| path.extension().is_some_and(|e| e == "json" || e == "log"));
        files
    };
    let before = texts();
    assert_eq!(before.len(), 5);
    let holdings = world.0.join("holdings");
    let symbols = [&id("OLD.NS"), &id("NEW.NS")];
    let change_all = || {
        let held = Renaming::hold(&dir, symbols, true).unwrap().unwrap();
        change(&world.paper(), &holdings, &held, symbols, true, now_ns())
            .map_err(|e| format!("{e:#}"))
    };
    let held = |symbol: &str| {
        let paper = PaperBackplane::open(&world.paper()).unwrap();
        let position = paper.ledger().position(&id(symbol));
        position.map(|p| p.net_qty()).unwrap_or_default()
    };

    // Another program has ordered the new symbol after the question.
    let mut paper = PaperBackplane::open(&world.paper()).unwrap();
    order(&mut paper, "NEW.NS", "b", now_ns());
    let refused = change_all().unwrap_err();
    assert!(refused.contains("a waiting order of its own"), "{refused}");
    assert!(texts() == before, "a file changed");
    assert_eq!(held("OLD.NS"), dec!(10));
    // The command says so before it asks.
    let feed = Feed {
        since_ns: 0,
        reused: false,
    };
    let asked = || -> bool { panic!("asked although it cannot be done") };
    let refused = world.rename_after(&feed, ["OLD.NS", "NEW.NS"], asked).await;
    assert!(refused.unwrap_err().to_string().contains("never joined"));
    paper.cancel_order("b").unwrap();
    drop(paper);

    // Something is in the way of the imports. Earlier runs must not go by a rename that was not done.
    let history = run_log::dir_beside(&world.paper());
    let lock = world.0.join("holdings/import.lock");
    let _ = std::fs::remove_file(&lock);
    std::fs::create_dir_all(&lock).unwrap();
    let failed = change_all().unwrap_err();
    assert!(failed.contains("run the same command again"), "{failed}");
    assert!(!run_log::was_renamed(&history, symbols[0], symbols[1]).unwrap());
    assert_eq!((held("OLD.NS"), held("NEW.NS")), (dec!(10), dec!(0)));
    std::fs::remove_dir(&lock).unwrap();

    // Something is in the way of the note itself.
    std::fs::write(&history, b"").unwrap();
    let failed = change_all().unwrap_err();
    assert!(failed.contains("run the same command again"), "{failed}");
    assert_eq!((held("OLD.NS"), held("NEW.NS")), (dec!(10), dec!(0)));
    std::fs::remove_file(&history).unwrap();
    let found = world.rename(0, ["OLD.NS", "NEW.NS"], true).await.unwrap();
    assert!(found.renamed);
    assert_eq!((held("OLD.NS"), held("NEW.NS")), (dec!(0), dec!(10)));
    assert!(!world.read("groww.json").contains("OLD.NS"));
    let saved = |strategy| run_days::look(&dir, strategy).unwrap().shares;
    assert_eq!(saved("sma")["AUTO:NEW.NS"].decided_ns, 7);
    assert_eq!(saved("other")["AUTO:KEPT.NS"].decided_ns, 7);
}

/// Two terminals with the same command. One of them must not take back what the other did.
#[test]
fn of_two_renames_at_once_one_is_done_whole() {
    for n in 0..10 {
        let world = World::new(&format!("two-{n}"));
        let one = || {
            let runtime = tokio::runtime::Builder::new_current_thread();
            let runtime = { runtime }.enable_all().build().unwrap();
            runtime
                .block_on(world.rename(0, ["OLD.NS", "NEW.NS"], true))
                .is_ok()
        };
        let done = std::thread::scope(|threads| {
            [threads.spawn(one), threads.spawn(one)].map(|t| t.join().unwrap())
        });
        // The second can still find the saved prices to move, and end well too.
        assert!(done.contains(&true));
        assert!(!world.read("groww.json").contains("OLD.NS"));
        let paper = PaperBackplane::open(&world.paper()).unwrap();
        let held = paper.ledger().position(&id("NEW.NS")).unwrap();
        assert_eq!(held.net_qty(), dec!(10));
    }
}

fn run_of(symbol: &str) -> run_log::Settings {
    let spec = stockwise_engine::resolve_strategy_spec("sma-cross", Qty::new(dec!(1))).unwrap();
    let spec = spec.with_symbols(&[id(symbol)]);
    let risk = WorkspaceConfig::default().risk;
    run_log::Settings::of(now_ns(), "sma-cross", None, None, &spec, "1m", risk)
}

#[tokio::test]
async fn a_share_does_not_move_to_other_money() {
    let world = World::new("money");
    let before = world.files();
    let refused = world.rename(0, ["OLD.NS", "NEWCO"], true).await;
    let refused = refused.unwrap_err().to_string();
    assert!(
        refused.contains("booked in INR") && refused.contains("quoted in USD"),
        "{refused}"
    );
    assert!(world.files() == before);
}

#[tokio::test]
async fn a_run_that_starts_while_the_question_waits_stops_the_rename() {
    let world = World::new("started");
    let feed = Feed {
        since_ns: 0,
        reused: false,
    };
    let symbols = ["OLD.NS", "NEW.NS"];
    let history = run_log::dir_beside(&world.paper());
    let days = run_days::dir_beside(&world.paper());
    for share in symbols {
        // By its notes, as of an older version.
        let mut on = None;
        let start = || {
            on = run_log::RunLog::start(&history, run_of(share)).ok();
            true
        };
        let refused = world.rename_after(&feed, symbols, start).await;
        assert!(
            refused.unwrap_err().to_string().contains("is still on"),
            "{share}"
        );
        drop(on);
        // By its lock, on minute bars, before the question and after it.
        let mut on = Vec::new();
        let start = || {
            on = run_days::be_on(&days, "sma-cross", &[id(share)]).unwrap();
            true
        };
        let refused = world.rename_after(&feed, symbols, start).await;
        assert!(
            refused.unwrap_err().to_string().contains("is still on"),
            "{share}"
        );
        let asked = || -> bool { panic!("asked although a run is on") };
        assert!(world.rename_after(&feed, symbols, asked).await.is_err());
        drop(on);
    }
    // One that has ended before the answer is found under the new symbol.
    let start = || {
        drop(run_log::RunLog::start(&history, run_of("OLD.NS")).unwrap());
        true
    };
    assert!(
        world
            .rename_after(&feed, symbols, start)
            .await
            .unwrap()
            .renamed
    );
    let runs = run_log::read_all(&history).unwrap();
    let names: Vec<_> = runs.iter().flat_map(|r| &r.settings.symbols).collect();
    assert!(names.iter().all(|s| *s == "AUTO:NEW.NS"), "{names:?}");
}

/// A strategy that never ran has no file yet that a rename could lock.
#[test]
fn no_run_starts_while_a_share_is_renamed() {
    let world = World::new("gate");
    let days = run_days::dir_beside(&world.paper());
    let ids = [&id("OLD.NS"), &id("NEW.NS")];
    let held = Renaming::hold(&days, ids, true).unwrap().unwrap();
    let begun = std::sync::atomic::AtomicUsize::new(0);
    let count = || begun.load(std::sync::atomic::Ordering::SeqCst);
    std::thread::scope(|threads| {
        for minutes in [true, false] {
            let (days, begun) = (&days, &begun);
            threads.spawn(move || {
                let share = [id("OLD.NS")];
                if minutes {
                    drop(run_days::be_on(days, "unseen", &share).unwrap());
                } else {
                    drop(run_days::Days::claim(days, "unseen", &share).unwrap());
                }
                begun.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            });
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(count(), 0);
        drop(held);
    });
    assert_eq!(count(), 2);
}

#[tokio::test]
async fn trouble_with_the_saved_prices_does_not_hide_that_the_rename_is_done() {
    let world = World::new("vault");
    let away = world.0.join("away");
    std::fs::rename(world.vault(), &away).unwrap();
    std::fs::write(world.vault(), b"no folder").unwrap();
    let symbols = ["OLD.NS", "NEW.NS"];
    let found = world.rename(0, symbols, true).await.unwrap();
    assert!(found.renamed);
    let told = |n: &String| n.contains("the rename is done, but the saved prices of OLD.NS");
    assert!(found.notes.iter().any(told), "{found:?}");

    // The same command moves them once that works again.
    std::fs::remove_file(world.vault()).unwrap();
    std::fs::rename(&away, world.vault()).unwrap();
    let found = world.rename(0, symbols, false).await.unwrap();
    assert!(
        !found.renamed && found.booked[0].contains("saved prices"),
        "{found:?}"
    );
    assert_eq!(world.saved("OLD.NS"), 20);
    // The files were moved before, and only the index still names them.
    let segments = world.vault().join("segments");
    std::fs::rename(&segments, world.0.join("moved")).unwrap();
    world.rename(0, symbols, true).await.unwrap();
    let vault = Vault::open(&world.vault()).unwrap();
    assert!(vault.list_segments(Some(&id("OLD.NS"))).unwrap().is_empty());
    assert!(world.rename(0, symbols, true).await.is_err());
}

/// A share has its new symbol in every paper account, also in one that nobody has open.
#[tokio::test]
async fn a_share_is_renamed_in_every_account() {
    let world = World::new("accounts");
    let symbols = ["OLD.NS", "NEW.NS"];
    let account = |name: &str| world.0.join("accounts").join(name).join("paper.db");
    let open = |name: &str| {
        let mut paper = PaperBackplane::open(&account(name)).unwrap();
        paper
            .ensure_currency_cash(Money::new(dec!(100000), Currency::INR))
            .unwrap();
        paper
    };
    order(&mut open("trend"), "OLD.NS", "t", now_ns());
    drop(open("empty"));
    let of = |paper: &PaperBackplane| -> Vec<String> {
        let orders = paper.open_orders().unwrap().into_iter();
        orders.map(|o| o.instrument.to_string()).collect()
    };

    // A `run` with it in any account stops all of it, before the question.
    let before = world.files();
    let dir = run_days::dir_beside(&account("trend"));
    let at_work = run_days::Days::claim(&dir, "sma", &[id("OLD.NS")]).unwrap();
    let asked = || -> bool { panic!("asked although it cannot be done") };
    let feed = Feed {
        since_ns: 0,
        reused: false,
    };
    let refused = world.rename_after(&feed, symbols, asked).await.unwrap_err();
    assert!(refused.to_string().contains("is still on"), "{refused}");
    drop(at_work);
    for (path, bytes) in before {
        let helper = path.extension().is_some_and(|e| e == "db-shm");
        assert!(helper || std::fs::read(&path).unwrap() == bytes, "{path:?}");
    }

    let found = world.rename(0, symbols, true).await.unwrap();
    assert!(found.renamed);
    assert_eq!(found.booked.len(), 3, "{found:#?}");
    assert!(
        found.booked[0].starts_with("paper account: 10 held"),
        "{found:#?}"
    );
    assert!(
        found.booked[1].starts_with("paper account trend: 0 held"),
        "{found:#?}"
    );
    let usual = PaperBackplane::open(&world.paper()).unwrap();
    assert!(usual.ledger().position(&id("NEW.NS")).is_some());
    assert_eq!(of(&open("trend")), ["AUTO:NEW.NS"]);
    // Earlier starts of `run` are found by the new symbol in each of them.
    for paper in world.papers() {
        let history = run_log::dir_beside(&paper.path);
        assert!(run_log::was_renamed(&history, &id("OLD.NS"), &id("NEW.NS")).unwrap());
    }
}

/// When one account cannot be changed, those before it are done and named, and the same command does the rest.
#[cfg(unix)]
#[tokio::test]
async fn a_rename_that_fails_in_one_account_is_finished_by_the_same_command() {
    use std::os::unix::fs::PermissionsExt;
    let world = World::new("one-fails");
    let symbols = ["OLD.NS", "NEW.NS"];
    let trend = world.0.join("accounts/trend/paper.db");
    let mut paper = PaperBackplane::open(&trend).unwrap();
    paper
        .deposit(Money::new(dec!(100000), Currency::INR))
        .unwrap();
    order(&mut paper, "OLD.NS", "t", now_ns());
    drop(paper);
    // Something is in the way of its notes.
    let history = run_log::dir_beside(&trend);
    std::fs::create_dir_all(&history).unwrap();
    let note = history.join("renames.log");
    std::fs::write(&note, "").unwrap();
    std::fs::set_permissions(&note, std::fs::Permissions::from_mode(0o400)).unwrap();
    let failed = format!("{:#}", world.rename(0, symbols, true).await.unwrap_err());
    assert!(
        failed.contains("renamed in the paper accounts usual and not yet in trend"),
        "{failed}"
    );
    std::fs::remove_file(&note).unwrap();
    let found = world.rename(0, symbols, true).await.unwrap();
    assert!(found.renamed);
    let paper = PaperBackplane::open(&trend).unwrap();
    assert_eq!(paper.open_orders().unwrap()[0].instrument, id("NEW.NS"));
    let usual = PaperBackplane::open(&world.paper()).unwrap();
    let held = usual.ledger().position(&id("NEW.NS")).unwrap();
    assert_eq!(held.net_qty(), dec!(10));
}
