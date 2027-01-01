//! Made-up shares. The numbers are worked out by hand next to each case.

use super::super::Holding;
use super::super::tests::Folder;
use super::*;
use crate::cli::config::ConfigLot;
use async_trait::async_trait;
use chrono::DateTime;
use rust_decimal_macros::dec;
use std::sync::Mutex;
use stockwise_types::{Bar, Price, Qty, SessionState, Split, Tick};
use stockwise_venues::History;

/// Tuesday, noon in India.
const NOW: &str = "2026-12-22T06:30:00Z";

fn at(time: &str) -> i64 {
    let time = DateTime::parse_from_rfc3339(time).unwrap();
    time.timestamp_nanos_opt().unwrap()
}

fn date(text: &str) -> NaiveDate {
    text.parse().unwrap()
}

fn id(symbol: &str) -> InstrumentId {
    symbol.parse().unwrap()
}

/// The open of a day in India.
fn open(day: &str) -> i64 {
    at(&format!("{day}T03:45:00Z"))
}

/// Symbol, first day of the new shares, new shares, old shares.
type Event = (&'static str, &'static str, Decimal, Decimal);

struct Feed {
    events: Vec<Event>,
    /// The day of the last finished bar and the time of the last price.
    last_bar: &'static str,
    priced: &'static str,
    down: bool,
    /// How long an answer takes.
    takes: Duration,
    asked: Mutex<Vec<String>>,
}

impl Feed {
    fn with(events: &[Event]) -> Self {
        Self {
            events: events.to_vec(),
            last_bar: "2026-12-21",
            priced: NOW,
            down: false,
            takes: Duration::ZERO,
            asked: Mutex::default(),
        }
    }

    fn asked(&self) -> usize {
        std::mem::take(&mut *self.asked.lock().unwrap()).len()
    }
}

#[async_trait]
impl MarketFeed for Feed {
    fn id(&self) -> &str {
        "made-up"
    }

    async fn fetch_quote(&self, id: &InstrumentId) -> Result<Tick, VenueError> {
        Ok(Tick {
            instrument: id.clone(),
            ts_ns: at(self.priced),
            last: Price::try_new(dec!(1)).unwrap(),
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
        unreachable!("a look asks for a range")
    }

    async fn fetch_history(
        &self,
        id: &InstrumentId,
        _: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<History, VenueError> {
        self.asked.lock().unwrap().push(id.symbol().to_string());
        tokio::time::sleep(self.takes).await;
        if self.down {
            return Err(VenueError::Disconnected("no connection".into()));
        }
        let price = Price::try_new(dec!(1)).unwrap();
        let of = self
            .events
            .iter()
            .filter(|(symbol, ..)| *symbol == id.symbol());
        let splits = of.map(|(_, day, new, old)| Split {
            instrument: id.clone(),
            ex_ns: open(day),
            ratio: SplitRatio::try_new(*new, *old),
        });
        Ok(History {
            bars: vec![Bar {
                instrument: id.clone(),
                open_ts_ns: open(self.last_bar),
                close_ts_ns: open(self.last_bar) + DAY_NS / 4,
                open: price,
                high: price,
                low: price,
                close: price,
                volume: dec!(1),
            }],
            splits: splits
                .filter(|s| (from_ns..=to_ns).contains(&s.ex_ns))
                .collect(),
            ..History::default()
        })
    }
}

fn save(folder: &Folder, broker: Broker, as_of: Option<&str>, shares: &[(&str, Decimal, Decimal)]) {
    let holding = |(symbol, quantity, average_price): &(&str, Decimal, Decimal)| Holding {
        isin: "INE000A00005".into(),
        symbol: (*symbol).into(),
        name: "MADE UP LIMITED".into(),
        quantity: *quantity,
        average_price: *average_price,
    };
    let snapshot = Snapshot {
        format: super::super::FORMAT,
        broker,
        as_of: as_of.map(date),
        holdings: shares.iter().map(holding).collect(),
        left_out: Vec::new(),
    };
    super::super::write_json(&snapshot_path(&folder.saved(), broker), &snapshot).unwrap();
}

/// Quantity and average cost of each lot, and what is said about splits.
type Seen = (Vec<(Decimal, Decimal)>, Vec<String>);

async fn see(folder: &Folder, cfg: &WorkspaceConfig, feed: &Feed, now: &str) -> Seen {
    let cache = folder.0.join("cache/splits.json");
    let mut told = false;
    let before = feed.asked.lock().unwrap().len();
    let saved = folder.saved();
    let looked = asked(feed, &saved, Some(&cache), cfg, at(now), || told = true);
    let (shown, failure) = looked.await.unwrap();
    let changes = shown.changes(failure.as_deref());
    // An AI app gets the shares and not the lines.
    assert_eq!(shown.split.len(), shown.splits.len());
    for ((_, corrected), line) in shown.split.iter().zip(&shown.splits) {
        assert_eq!(*corrected, line.contains(" are shown as "), "{line}");
    }
    let cfg = shown.cfg;
    // The user hears of a wait, and only of a wait.
    assert_eq!(told, feed.asked.lock().unwrap().len() > before);
    let lots = cfg.lots.iter();
    let lots = lots.map(|l| (l.qty.as_decimal(), l.unit_cost.as_decimal()));
    (lots.collect(), changes)
}

/// The share `A.NS`, held as the file from `as_of` says, after `events`.
async fn after(tag: &str, as_of: Option<&str>, own: (Decimal, Decimal), events: &[Event]) -> Seen {
    let folder = Folder::new(&format!("splits-{tag}"));
    save(&folder, Broker::Groww, as_of, &[("A.NS", own.0, own.1)]);
    see(
        &folder,
        &WorkspaceConfig::default(),
        &Feed::with(events),
        NOW,
    )
    .await
}

#[tokio::test]
async fn an_older_file_is_shown_in_the_shares_of_today() {
    let file = Some("2026-12-01");
    for (tag, own, events, want) in [
        // A bonus of one for one: 10 become 20. What they cost, 15000, is now 750 each.
        (
            "bonus",
            (dec!(10), dec!(1500)),
            &[("A.NS", "2026-12-10", dec!(2), dec!(1))][..],
            (dec!(20), dec!(750)),
        ),
        // A face value of 10 becomes 2, so five for one: 7 are 35, and 3500 are 100 each.
        (
            "face",
            (dec!(7), dec!(500)),
            &[("A.NS", "2026-12-10", dec!(5), dec!(1))],
            (dec!(35), dec!(100)),
        ),
        // Ten old ones become one: 30 are 3, and 360 are 120 each.
        (
            "reverse",
            (dec!(30), dec!(12)),
            &[("A.NS", "2026-12-10", dec!(1), dec!(10))],
            (dec!(3), dec!(120)),
        ),
        // Two for one and then five for one: 3 are 6 and then 30, and 3000 are 100 each.
        (
            "two",
            (dec!(3), dec!(1000)),
            &[
                ("A.NS", "2026-12-15", dec!(5), dec!(1)),
                ("A.NS", "2026-12-04", dec!(2), dec!(1)),
            ],
            (dec!(30), dec!(100)),
        ),
    ] {
        let (lots, said) = after(tag, file, own, events).await;
        assert_eq!(lots, [want], "{tag}");
        assert_eq!(
            lots[0].0 * lots[0].1,
            own.0 * own.1,
            "{tag}: the cost stays"
        );
        assert_eq!(said.len(), 1, "{said:?}");
        let numbers = format!(
            "{} shares at {} are shown as {} at {}",
            own.0, own.1, want.0, want.1
        );
        assert!(
            said[0].starts_with("A.NS: ") && said[0].contains(&numbers),
            "{said:?}"
        );
        assert!(!said[0].contains("fraction"), "{said:?}");
    }
}

/// A bonus of one for two: 5 shares are 7.5, and 450 are 60 each.
#[tokio::test]
async fn a_fraction_stays_visible() {
    let bonus = ("A.NS", "2026-12-10", dec!(3), dec!(2));
    let (lots, said) = after("half", Some("2026-12-01"), (dec!(5), dec!(90)), &[bonus]).await;
    assert_eq!(lots, [(dec!(7.5), dec!(60))]);
    assert!(said[0].contains("pays out the fraction"), "{said:?}");
}

#[tokio::test]
async fn a_newer_file_is_not_corrected_again() {
    let folder = Folder::new("splits-newer");
    let bonus = [("A.NS", "2026-12-10", dec!(2), dec!(1))];
    let (cfg, feed) = (WorkspaceConfig::default(), Feed::with(&bonus));
    save(
        &folder,
        Broker::Groww,
        Some("2026-12-09"),
        &[("A.NS", dec!(10), dec!(1500))],
    );
    let path = snapshot_path(&folder.saved(), Broker::Groww);
    let before = std::fs::read(&path).unwrap();
    for _ in 0..2 {
        let (lots, _) = see(&folder, &cfg, &feed, NOW).await;
        assert_eq!(lots, [(dec!(20), dec!(750))]);
    }
    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "the saved file stays"
    );
    // The new file has the new number. Right after the split it can still be the old one.
    for (as_of, named) in [
        ("2026-12-10", true),
        ("2026-12-14", true),
        ("2026-12-15", false),
    ] {
        save(
            &folder,
            Broker::Groww,
            Some(as_of),
            &[("A.NS", dec!(20), dec!(750))],
        );
        let (lots, said) = see(&folder, &cfg, &feed, NOW).await;
        assert_eq!(lots, [(dec!(20), dec!(750))], "{as_of}");
        assert_eq!(said.len(), usize::from(named), "{as_of}: {said:?}");
        assert!(
            said.iter()
                .all(|s| s.contains("compare 20 shares with your broker"))
        );
    }
}

#[tokio::test]
async fn nothing_is_guessed() {
    let own = (dec!(10), dec!(1500));
    let bonus = ("A.NS", "2026-12-10", dec!(2), dec!(1));
    // A demerger, which the source names with an odd ratio. The clear one before it is not used either.
    let demerger = ("A.NS", "2026-12-15", dec!(1281), dec!(1000));
    let (lots, said) = after("demerger", Some("2026-12-01"), own, &[bonus, demerger]).await;
    assert_eq!(lots, [own]);
    assert!(
        said[0].contains("demerger") && said[0].contains("2026-12-15"),
        "{said:?}"
    );
    // A file without a date.
    let (lots, said) = after("undated", None, own, &[bonus]).await;
    assert_eq!(lots, [own]);
    assert!(said[0].contains("2 for 1 on 2026-12-10"), "{said:?}");
    assert!(
        said[0].contains("has no date") && said[0].contains("import a new one"),
        "{said:?}"
    );
    // After some months nobody needs to hear of it.
    let long_ago = ("A.NS", "2026-08-10", dec!(2), dec!(1));
    assert_eq!(
        after("old", None, own, &[long_ago]).await,
        (vec![own], vec![])
    );
    // Without a split there is nothing to say.
    let none = after("none", Some("2026-12-01"), own, &[]).await;
    assert_eq!(none, (vec![own], vec![]));
}

/// Two typed lots and an import of the same share. Only the import has a date.
#[tokio::test]
async fn a_typed_lot_is_named_and_stays() {
    let folder = Folder::new("splits-typed");
    save(
        &folder,
        Broker::Zerodha,
        Some("2026-12-01"),
        &[("A.NS", dec!(4), dec!(100))],
    );
    let lot = |symbol: &str| ConfigLot {
        symbol: id(symbol),
        qty: Qty::new(dec!(10)),
        unit_cost: Price::try_new(dec!(1500)).unwrap(),
        fee: Decimal::ZERO,
    };
    let cfg = WorkspaceConfig {
        lots: vec![lot("A.NS"), lot("A.NS"), lot("BTC-USD")],
        ..WorkspaceConfig::default()
    };
    let feed = Feed::with(&[("A.NS", "2026-12-10", dec!(2), dec!(1))]);
    let (lots, said) = see(&folder, &cfg, &feed, NOW).await;
    let typed = (dec!(10), dec!(1500));
    assert_eq!(lots, [typed, typed, typed, (dec!(8), dec!(50))]);
    assert_eq!(said.len(), 2, "{said:?}");
    assert!(
        said[1].contains("[[lots]]") && said[1].contains("2 for 1 on 2026-12-10"),
        "{said:?}"
    );
    // A coin is not asked for.
    assert_eq!(*feed.asked.lock().unwrap(), ["A.NS"]);
}

/// On the first day the last price can still be one of an old share. 20 shares at that price would be twice
/// what they are worth.
#[tokio::test]
async fn the_new_number_waits_for_a_price_of_the_new_shares() {
    let folder = Folder::new("splits-first-day");
    save(
        &folder,
        Broker::Groww,
        Some("2026-12-01"),
        &[("A.NS", dec!(10), dec!(1500))],
    );
    let mut feed = Feed::with(&[("A.NS", "2026-12-22", dec!(2), dec!(1))]);
    let cfg = WorkspaceConfig::default();
    // Asked before the open, the source does not name it yet.
    let (lots, said) = see(&folder, &cfg, &feed, "2026-12-22T03:00:00Z").await;
    assert_eq!((lots, said), (vec![(dec!(10), dec!(1500))], vec![]));
    feed.priced = "2026-12-21T09:59:00Z";
    let (lots, said) = see(&folder, &cfg, &feed, "2026-12-22T03:46:00Z").await;
    assert_eq!(lots, [(dec!(10), dec!(1500))]);
    assert!(
        said[0].contains("once the new shares have a price"),
        "{said:?}"
    );
    feed.priced = "2026-12-22T03:46:30Z";
    let (lots, _) = see(&folder, &cfg, &feed, "2026-12-22T03:47:00Z").await;
    assert_eq!(lots, [(dec!(20), dec!(750))]);
}

#[tokio::test]
async fn each_share_is_asked_for_once_a_day() {
    let folder = Folder::new("splits-cache");
    let shares = [("A.NS", dec!(10), dec!(1500)), ("B.NS", dec!(1), dec!(5))];
    save(&folder, Broker::Groww, Some("2026-12-01"), &shares);
    let mut feed = Feed::with(&[("A.NS", "2026-12-10", dec!(2), dec!(1))]);
    let cfg = WorkspaceConfig::default();
    for (now, asked) in [
        (NOW, 2),
        ("2026-12-22T12:00:00Z", 0),
        ("2026-12-23T03:00:00Z", 2),
        ("2026-12-23T04:00:00Z", 2),
    ] {
        see(&folder, &cfg, &feed, now).await;
        assert_eq!(feed.asked(), asked, "{now}");
    }
    // An older file needs earlier days.
    save(&folder, Broker::Groww, Some("2026-11-01"), &shares);
    see(&folder, &cfg, &feed, "2026-12-23T05:00:00Z").await;
    assert_eq!(feed.asked(), 2);
    // Without a connection the known split still counts, and the rest is said once.
    feed.down = true;
    let (lots, said) = see(&folder, &cfg, &feed, "2026-12-24T05:00:00Z").await;
    assert_eq!(lots, [(dec!(20), dec!(750)), (dec!(1), dec!(5))]);
    assert_eq!((feed.asked(), said.len()), (2, 2), "{said:?}");
    assert!(
        said[1].contains("not known") && said[1].contains("A.NS, B.NS"),
        "{said:?}"
    );
    assert!(said[1].contains("no connection"), "{said:?}");
}

/// Forty shares, and one second for each answer: eight rounds of five fit into the ten seconds. One after the other,
/// thirty of them would have to wait for the next view.
#[tokio::test(start_paused = true)]
async fn many_shares_are_asked_for_a_few_at_a_time() {
    let folder = Folder::new("splits-many");
    let names: Vec<String> = (10..50).map(|n| format!("S{n}.NS")).collect();
    let shares: Vec<_> = names
        .iter()
        .map(|name| (name.as_str(), dec!(10), dec!(1500)))
        .collect();
    save(&folder, Broker::Groww, Some("2026-12-01"), &shares);
    let mut feed = Feed::with(&[("S49.NS", "2026-12-10", dec!(2), dec!(1))]);
    feed.takes = Duration::from_secs(1);
    let cfg = WorkspaceConfig::default();
    let began = Instant::now();
    let (lots, said) = see(&folder, &cfg, &feed, NOW).await;
    assert_eq!(began.elapsed().as_secs(), 8);
    assert_eq!((feed.asked(), said.len()), (40, 1), "{said:?}");
    assert_eq!(lots[38..], [(dec!(10), dec!(1500)), (dec!(20), dec!(750))]);

    // Without a connection it stops after the first few.
    feed.down = true;
    see(&folder, &cfg, &feed, "2026-12-23T06:30:00Z").await;
    assert_eq!(feed.asked(), 5);
    // A source that never answers holds a view up for ten seconds, and the next one goes on.
    (feed.down, feed.takes) = (false, Duration::from_secs(60));
    let began = Instant::now();
    let (_, said) = see(&folder, &cfg, &feed, "2026-12-23T06:30:00Z").await;
    assert_eq!(began.elapsed().as_secs(), 10);
    assert!(
        said.last().unwrap().contains("the price source is slow"),
        "{said:?}"
    );
}

/// `order rename` changes the symbol in the saved file. Number, cost and date stay those of the broker's file, so the
/// split counts once, whether the share was shown under its old symbol before that or not.
#[tokio::test]
async fn a_share_with_a_new_symbol_gets_its_split_once() {
    // 10 shares at 1500 are 20 at 750, and the 4 at 100 that were there under the new symbol are 8 at 50.
    let want = [(dec!(20), dec!(750)), (dec!(8), dec!(50))];
    let cfg = WorkspaceConfig::default();
    for shown_before in [true, false] {
        let folder = Folder::new(&format!("splits-renamed-{shown_before}"));
        let shares = [
            ("OLD.NS", dec!(10), dec!(1500)),
            ("NEW.NS", dec!(4), dec!(100)),
        ];
        save(&folder, Broker::Groww, Some("2026-12-01"), &shares);
        if shown_before {
            let both = [
                ("OLD.NS", "2026-12-10", dec!(2), dec!(1)),
                ("NEW.NS", "2026-12-10", dec!(2), dec!(1)),
            ];
            let (lots, _) = see(&folder, &cfg, &Feed::with(&both), NOW).await;
            assert_eq!(lots, want);
        }
        super::super::rename(&folder.saved(), &id("OLD.NS"), &id("NEW.NS")).unwrap();
        // Yahoo now has the whole history, with the split, under the new symbol only.
        let feed = Feed::with(&[("NEW.NS", "2026-12-10", dec!(2), dec!(1))]);
        for _ in 0..2 {
            let (lots, said) = see(&folder, &cfg, &feed, NOW).await;
            assert_eq!(lots, want, "shown before: {shown_before}");
            assert_eq!(said.len(), 2, "{said:?}");
            assert!(said.iter().all(|s| s.starts_with("NEW.NS: ")), "{said:?}");
        }
        assert!(!feed.asked.lock().unwrap().contains(&"OLD.NS".to_string()));
        let saved = load(&folder.saved(), Broker::Groww).unwrap().unwrap();
        let saved: Vec<_> = saved
            .holdings
            .iter()
            .map(|h| (h.symbol.as_str(), h.quantity, h.average_price))
            .collect();
        let file = [
            ("NEW.NS", dec!(10), dec!(1500)),
            ("NEW.NS", dec!(4), dec!(100)),
        ];
        assert_eq!(saved, file);
        // The file of the broker from after the split has the new number, and is not corrected.
        save(
            &folder,
            Broker::Groww,
            Some("2026-12-20"),
            &[("NEW.NS", dec!(28), dec!(550))],
        );
        let (lots, said) = see(&folder, &cfg, &feed, NOW).await;
        assert_eq!((lots, said), (vec![(dec!(28), dec!(550))], vec![]));
    }
}

/// CSV holdings have no date (`as_of: None`), so they take part in split checks like any other undated import:
/// recent splits are named without guessing a correction, and older ones are not.
#[tokio::test]
async fn csv_holdings_without_a_date_name_recent_splits_without_guessing() {
    let tables =
        super::super::table::parse(b"symbol,quantity,average_price\nA.NS,10,1500\n").unwrap();
    let read = super::super::own::holdings(&tables).unwrap();
    assert_eq!(read.as_of, None);
    let own = (read.held[0].quantity, read.held[0].average_price.unwrap());

    let folder = Folder::new("splits-csv");
    save(&folder, Broker::Csv, None, &[("A.NS", own.0, own.1)]);
    let bonus = ("A.NS", "2026-12-10", dec!(2), dec!(1));
    let (lots, said) = see(
        &folder,
        &WorkspaceConfig::default(),
        &Feed::with(&[bonus]),
        NOW,
    )
    .await;
    assert_eq!(lots, [own]);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(
        said[0].contains("2 for 1 on 2026-12-10")
            && said[0].contains("Your CSV file has no date")
            && said[0].contains("nothing was corrected"),
        "{said:?}"
    );

    let old_folder = Folder::new("splits-csv-old");
    save(&old_folder, Broker::Csv, None, &[("A.NS", own.0, own.1)]);
    let long_ago = ("A.NS", "2026-08-10", dec!(2), dec!(1));
    let (lots, said) = see(
        &old_folder,
        &WorkspaceConfig::default(),
        &Feed::with(&[long_ago]),
        NOW,
    )
    .await;
    assert_eq!((lots, said), (vec![own], vec![]));
}

/// A new split shows with the open. So an answer from before it says nothing when the source is down later.
#[tokio::test]
async fn an_answer_from_before_the_open_is_not_certain_afterwards() {
    let folder = Folder::new("splits-by-broker");
    let day = Some("2026-12-15");
    save(
        &folder,
        Broker::Groww,
        day,
        &[("A.NS", dec!(10), dec!(1500))],
    );
    for (answered, sure) in [
        ("2026-12-22T03:00:00Z", false),
        ("2026-12-22T04:00:00Z", true),
    ] {
        let answer = Answer {
            from: date("2026-12-01"),
            at_ns: at(answered),
            splits: Vec::new(),
        };
        let known = Known(BTreeMap::from([(key(&id("A.NS")), answer)]));
        let mut feed = Feed::with(&[]);
        feed.down = true;
        let found = by_broker_from(&feed, &folder.saved(), known, at(NOW)).await;
        let (found, failure) = found.unwrap();
        assert_eq!(found[0].1.unknown.is_empty(), sure, "{answered}");
        assert_eq!(failure.is_none(), sure, "{answered}");
    }
}

/// One split counts already, and the new shares of a second one have no price yet.
#[tokio::test]
async fn a_split_to_come_is_not_certain_also_after_an_earlier_one() {
    let folder = Folder::new("splits-second");
    let day = Some("2026-12-01");
    save(
        &folder,
        Broker::Groww,
        day,
        &[("A.NS", dec!(10), dec!(1500))],
    );
    let first = ("A.NS", "2026-12-10", dec!(2), dec!(1));
    let second = ("A.NS", "2026-12-22", dec!(5), dec!(1));
    for (events, sure) in [(vec![first], true), (vec![first, second], false)] {
        let mut feed = Feed::with(&events);
        feed.priced = "2026-12-21T09:59:00Z";
        let found = by_broker_from(&feed, &folder.saved(), Known::default(), at(NOW)).await;
        let (found, _) = found.unwrap();
        let shown = &found[0].1;
        assert_eq!(shown.cfg.lots[0].qty.as_decimal(), dec!(20));
        assert_eq!(shown.split.iter().all(|(_, corrected)| *corrected), sure);
        assert_eq!(shown.splits.len(), 1, "{:?}", shown.splits);
        let note = &shown.splits[0];
        assert!(note.contains("2 for 1 on 2026-12-10"), "{note}");
        if sure {
            assert!(!note.contains("once the new shares have a price"), "{note}");
        } else {
            assert!(
                note.contains("5 for 1 on 2026-12-22")
                    && note.contains("once the new shares have a price"),
                "{note}"
            );
        }
    }
}
