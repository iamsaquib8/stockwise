use super::*;
use crate::cli::run_days::Days;
use rust_decimal_macros::dec;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use stockwise_engine::{CostModel, PaperBackplane};
use stockwise_types::{
    Bar, Currency, Money, OrderIntent, OrderType, Price, Qty, RiskLimits, SessionState, Side, Tick,
    TimeInForce,
};
use stockwise_vault::{OwnPrices, Vault};

/// 27 December 2026.
const NOW: i64 = 20_814 * DAY_NS;

const RENAMED: &str = "{\"old\":\"AUTO:A.NS\",\"new\":\"AUTO:B.NS\",\"at_ns\":1}\n";

struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn id(symbol: &str) -> InstrumentId {
    symbol.parse().unwrap()
}

fn bar(symbol: &str, open_ts_ns: i64) -> Bar {
    let price = Price::try_new(dec!(100)).unwrap();
    Bar {
        instrument: id(symbol),
        open_ts_ns,
        close_ts_ns: open_ts_ns + 59_000_000_000,
        open: price,
        high: price,
        low: price,
        close: price,
        volume: dec!(10),
    }
}

impl Home {
    fn new(tag: &str) -> Self {
        let name = format!("stockwise-copy-{tag}-{}", std::process::id());
        let home = Self(std::env::temp_dir().join(name));
        let _ = fs::remove_dir_all(&home.0);
        fs::create_dir_all(home.0.join("data")).unwrap();
        home
    }

    fn places(&self) -> Places {
        let data = self.0.join("data");
        Places {
            account: data.join("paper.db"),
            others: Vec::new(),
            signals: data.join("signals.db"),
            holdings: Some(self.0.join("settings/holdings")),
            settings: Some(self.0.join("settings/config.toml")),
            vault: data.join("vault"),
        }
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn paper(&self) -> PaperBackplane {
        let mut paper = PaperBackplane::open(&self.places().account).unwrap();
        paper
            .ensure_currency_cash(Money::new(dec!(100000), Currency::USD))
            .unwrap();
        paper
    }

    fn target(&self) -> PathBuf {
        self.0.join("elsewhere/copy")
    }

    fn copy(&self, recorded: bool) -> Result<Report> {
        copy(&self.target(), &self.places(), recorded, NOW)
    }

    /// Of data that is not damaged, so nothing may be missing without a need.
    fn copy_of_all(&self, recorded: bool) -> Report {
        let report = self.copy(recorded).unwrap();
        let failed = |text: &&String| text.contains("could not be copied");
        assert_eq!(report.left_out.iter().find(failed), None);
        report
    }
}

fn buy(paper: &mut PaperBackplane, id: &str) {
    let intent = OrderIntent::Submit {
        client_order_id: id.into(),
        instrument: "AAPL".parse().unwrap(),
        side: Side::Buy,
        qty: Qty::new(dec!(1)),
        order_type: OrderType::Market,
        tif: TimeInForce::Day,
    };
    let limits = RiskLimits {
        max_order_notional: dec!(100000),
        max_position_weight_pct: dec!(100),
        max_daily_loss: dec!(100000),
        kill_switch_armed: false,
    };
    let price = Price::try_new(dec!(1)).unwrap();
    paper
        .execute_order(&intent, price, Currency::USD, &CostModel::none(), &limits)
        .unwrap();
}

fn counts(report: &Report) -> Vec<(&str, usize)> {
    let pieces = report.copied.iter();
    pieces.map(|piece| (piece.name, piece.count)).collect()
}

/// Every file with its text.
fn files(folder: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(files(&path));
        } else {
            let text = fs::read(&path).unwrap();
            found.push((path, text));
        }
    }
    found.sort();
    found
}

/// An account and one of everything else.
fn full(tag: &str) -> Home {
    let home = Home::new(tag);
    buy(&mut home.paper(), "cli-1");
    drop(stockwise_engine::SignalLog::open(&home.places().signals).unwrap());
    drop(stockwise_engine::AlertNotes::open(&home.0.join("data/alerts.db")).unwrap());
    let days = Days::claim(&home.0.join("data/run-days"), "sma", &[id("AAPL")]);
    days.unwrap().unwrap().note(&id("AAPL"), 7, None).unwrap();
    home.write("data/run-history/1-1.jsonl", "{}\n");
    home.write("data/run-history/draft.new", "half");
    home.write("data/run-history/renames.log", RENAMED);
    home.write("data/tested.jsonl", "{}\n");
    home.write("data/tested-curves/0a.json", "{}");
    home.write("data/tested-curves/0a.7.tmp", "half");
    home.write("data/watchlists.json", "{}");
    home.write("data/watchlists.json.lock", "");
    home.write("data/paused.json", "{}");
    home.write("data/best-days.json", "{}");
    home.write("data/reports/2026-11.html", "<p>");
    home.write("data/staged/1.waiting.json", "{}");
    home.write("data/runs/1-1.json", "{}");
    home.write(
        "settings/config.toml",
        "alert_webhook = \"https://example.com/hook\"\n",
    );
    home.write("settings/holdings/zerodha.json", "{}");
    home.write("settings/holdings/zerodha.json.7.tmp", "half");

    let vault = home.places().vault;
    let own = OwnPrices::open(&vault).unwrap();
    let days: Vec<Bar> = (0..40).map(|n| bar("MSFT", n * DAY_NS)).collect();
    own.replace(&id("MSFT"), SegmentKind::Bars1d, &days, true)
        .unwrap();
    let vault = Vault::open(&vault).unwrap();
    for (symbol, kind, open) in [
        ("AAPL", SegmentKind::Bars1d, NOW - 400 * DAY_NS),
        ("TSLA", SegmentKind::Bars1m, NOW - 100 * DAY_NS),
        ("NVDA", SegmentKind::Bars1m, NOW - 2 * DAY_NS),
        ("BTC-USD", SegmentKind::Bars1m, NOW - 100 * DAY_NS),
    ] {
        vault
            .write_bars(&id(symbol), kind, &[bar(symbol, open)])
            .unwrap();
        vault
            .add_coverage(&id(symbol), kind, open, open + DAY_NS)
            .unwrap();
    }
    let price = Price::try_new(dec!(5)).unwrap();
    let tick = Tick {
        instrument: id("INFY.NS"),
        ts_ns: NOW - DAY_NS,
        last: price,
        size: Qty::new(dec!(1)),
        bid: None,
        ask: None,
        session: SessionState::Regular,
    };
    vault.write_ticks(&id("INFY.NS"), &[tick]).unwrap();
    home
}

#[test]
fn a_copy_has_everything_that_cannot_be_downloaded_again() {
    let home = full("full");
    let before = files(&home.0);
    let report = home.copy_of_all(false);
    assert_eq!(
        counts(&report),
        [
            ("run_notes", 3),
            ("paper_account", 1),
            ("paused_strategies", 1),
            ("best_days", 1),
            ("saved_signals", 1),
            ("alert_notes", 1),
            ("holdings", 1),
            ("watchlists", 1),
            ("tested", 1),
            ("tested_curves", 1),
            ("reports", 1),
            ("settings", 1),
            ("own_prices", 1),
        ]
    );
    assert_eq!(report.folder, home.target());
    assert_eq!(report.left_out.len(), 1, "{:?}", report.left_out);
    let left = &report.left_out[0];
    assert!(left.contains("INFY.NS, TSLA."), "{left}");
    assert!(left.contains("`--recorded`"), "{left}");
    assert!(report.notes.is_empty(), "{:?}", report.notes);

    let copy = home.target();
    let names: Vec<String> = files(&copy)
        .iter()
        .map(|(path, _)| path.strip_prefix(&copy).unwrap().display().to_string())
        .map(|name| name.replace('\\', "/"))
        .filter(|name| !name.starts_with("vault"))
        .collect();
    let want = [
        "alerts.db",
        "best-days.json",
        "config.toml",
        "holdings/zerodha.json",
        "paper.db",
        "paused.json",
        "reports/2026-11.html",
        "run-days/sma.json",
        "run-history/1-1.jsonl",
        "run-history/renames.log",
        "signals.db",
        "tested-curves/0a.json",
        "tested.jsonl",
        "watchlists.json",
    ];
    assert_eq!(names, want);
    let renamed = fs::read_to_string(copy.join("run-history/renames.log"));
    assert_eq!(renamed.unwrap(), RENAMED);
    let paper = PaperBackplane::open_read_only(&copy.join("paper.db"));
    assert_eq!(paper.unwrap().unwrap().ledger().fills.len(), 1);
    let own = OwnPrices::open(&copy.join("vault")).unwrap();
    let d1 = SegmentKind::Bars1d;
    let bars = own.vault().read_bars(&id("MSFT"), d1, 0, NOW).unwrap();
    assert_eq!(bars.len(), 40);
    assert_eq!(own.split_adjusted(&id("MSFT"), d1).unwrap(), Some(true));
    let vault = Vault::open(&copy.join("vault")).unwrap();
    assert!(vault.list_segments(None).unwrap().is_empty());
    // The user's data is as it was.
    let after: Vec<_> = files(&home.0)
        .into_iter()
        .filter(|(path, _)| !path.starts_with(&copy))
        .collect();
    let changed = after.iter().filter(|file| !before.contains(file));
    let changed: Vec<_> = changed.map(|(path, _)| path).collect();
    assert!(
        changed.is_empty() && after.len() == before.len(),
        "{changed:?}"
    );
}

#[test]
fn recorded_prices_come_along_when_asked_for() {
    let home = full("recorded");
    let report = home.copy_of_all(true);
    assert!(counts(&report).contains(&("recorded_prices", 2)));
    assert!(counts(&report).contains(&("own_prices", 1)));
    assert!(report.left_out.is_empty(), "{:?}", report.left_out);
    let vault = Vault::open(&home.target().join("vault")).unwrap();
    let ticks = vault.read_ticks(&id("INFY.NS"), 0, NOW).unwrap();
    assert_eq!(ticks.len(), 1);
    let covered = |symbol, kind| vault.coverage(&id(symbol), kind).unwrap().len();
    assert_eq!(covered("TSLA", SegmentKind::Bars1m), 1);
    // The copy must not say that it has the prices that were left out, or nobody would load them.
    assert_eq!(covered("AAPL", SegmentKind::Bars1d), 0);
    assert_eq!(covered("NVDA", SegmentKind::Bars1m), 0);
}

#[cfg(unix)]
#[test]
fn only_the_user_can_read_the_copy() {
    use std::os::unix::fs::PermissionsExt;
    let home = full("private");
    home.copy_of_all(true);
    let mut folders = vec![home.target()];
    while let Some(folder) = folders.pop() {
        let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&folder), 0o700, "{}", folder.display());
        for entry in fs::read_dir(&folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else {
                assert_eq!(mode(&path), 0o600, "{}", path.display());
            }
        }
    }
}

/// Another program keeps the account open and writes all the time.
#[test]
fn a_copy_is_whole_while_others_write() {
    let home = Home::new("writes");
    let mut paper = home.paper();
    buy(&mut paper, "cli-0");
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = Arc::clone(&stop);
    let writer = std::thread::spawn(move || {
        let mut n = 1;
        while !stopped.load(Ordering::Relaxed) {
            buy(&mut paper, &format!("cli-{n}"));
            n += 1;
        }
        n
    });
    let mut last = 0;
    for n in 0..5 {
        let target = home.0.join(format!("copy-{n}"));
        copy(&target, &home.places(), false, NOW).unwrap();
        let copied = PaperBackplane::open_read_only(&target.join("paper.db"));
        let fills = copied.unwrap().unwrap().ledger().fills.len();
        assert!(fills >= last.max(1), "{fills} after {last}");
        last = fills;
        assert!(!target.join("paper.db-wal").exists());
    }
    stop.store(true, Ordering::Relaxed);
    assert!(writer.join().unwrap() >= last);
}

#[test]
fn nothing_is_overwritten() {
    let home = full("there");
    let target = home.target();
    fs::create_dir_all(&target).unwrap();
    let refused = |target: &Path| {
        let error = copy(target, &home.places(), false, NOW).unwrap_err();
        error.to_string()
    };
    // Also an empty folder, a file, and a link that leads nowhere.
    assert!(refused(&target).contains("exists already"));
    let file = home.0.join("file");
    fs::write(&file, "mine").unwrap();
    assert!(refused(&file).contains("exists already"));
    assert_eq!(fs::read_to_string(&file).unwrap(), "mine");
    #[cfg(unix)]
    {
        let link = home.0.join("link");
        std::os::unix::fs::symlink(home.0.join("nowhere"), &link).unwrap();
        assert!(refused(&link).contains("exists already"));
    }
    assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
    // Inside the data it would be copied into itself.
    for inside in ["data/copy", "data/reports/new/copy", "settings/copy"] {
        let why = refused(&home.0.join(inside));
        assert!(why.contains("inside a folder that StockWise uses"), "{why}");
        assert!(!home.0.join("data/reports/new").exists());
    }
}

#[test]
fn an_interrupted_copy_is_not_taken_for_a_whole_one() {
    let home = full("interrupted");
    let from = home.places();
    // The program is killed after the notes.
    let mut draft = Draft::begin(&home.target(), &from).unwrap();
    draft.notes(&from).unwrap();
    let left = draft.folder.clone();
    std::mem::forget(draft);
    assert!(!home.target().exists());
    assert!(left.ends_with("elsewhere/copy.unfinished"));

    let report = home.copy_of_all(false);
    assert!(report.notes[0].contains("copy.unfinished is of another copy"));
    assert!(home.target().join("paper.db").exists() && left.exists());
    let beside = fs::read_dir(home.target().parent().unwrap()).unwrap();
    assert_eq!(beside.count(), 2);

    // Two at the same moment do not share a folder.
    let third = home.0.join("elsewhere/third");
    let first = Draft::begin(&third, &from).unwrap();
    let second = Draft::begin(&third, &from).unwrap();
    assert_ne!(first.folder, second.folder);
    drop(second);
    assert!(first.folder.exists());
    drop(first);

    // After an error nothing is left.
    let broken = Home::new("broken");
    broken.write(
        "data/paper.db",
        "this is no database, but it is long enough to be read as one",
    );
    let error = format!("{:#}", broken.copy(false).unwrap_err());
    assert!(error.contains("paper.db"), "{error}");
    let left = fs::read_dir(broken.target().parent().unwrap()).unwrap();
    assert_eq!(left.count(), 0);
}

#[test]
fn a_damaged_file_of_own_prices_is_named_and_does_not_stop_the_copy() {
    let home = full("damaged");
    let segments = files(&home.0.join("data/vault/own/segments"));
    let (path, mut bytes) = segments[0].clone();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    fs::write(path, bytes).unwrap();
    let report = home.copy_of_all(false);
    assert_eq!(report.notes.len(), 1, "{:?}", report.notes);
    let note = &report.notes[0];
    assert!(note.contains("MSFT") && note.contains("damaged"), "{note}");
    assert!(home.target().join("paper.db").exists());
}

/// Only the account and its notes are worth stopping for.
#[test]
fn broken_signals_or_lists_of_prices_are_named_and_the_account_is_copied() {
    let home = full("lists");
    let junk = "this is no database, but it is long enough to be read as one";
    for database in ["signals.db", "vault/catalog.db", "vault/own/catalog.db"] {
        let path = format!("data/{database}");
        let _ = fs::remove_file(home.0.join(format!("{path}-wal")));
        home.write(&path, junk);
    }
    for (recorded, name) in [(false, "one"), (true, "two")] {
        let target = home.0.join(name);
        let report = copy(&target, &home.places(), recorded, NOW).unwrap();
        let left = &report.left_out;
        assert_eq!(left.len(), 3, "{left:?}");
        for (text, what) in left.iter().zip(["signals", "recorded prices", "own files"]) {
            assert!(
                text.contains(what) && text.contains("could not be copied"),
                "{text}"
            );
        }
        assert!(counts(&report).contains(&("paper_account", 1)));
        let paper = PaperBackplane::open_read_only(&target.join("paper.db"));
        assert_eq!(paper.unwrap().unwrap().ledger().fills.len(), 1);
        assert!(!target.join("signals.db").exists() && !target.join("vault/own").exists());
    }
    // A list of a newer version is not changed, and not read.
    let list = home.0.join("data/vault/own/catalog.db");
    fs::remove_file(&list).unwrap();
    let newer = rusqlite::Connection::open(&list).unwrap();
    newer
        .execute_batch("CREATE TABLE later (x); PRAGMA user_version = 99;")
        .unwrap();
    drop(newer);
    let report = copy(&home.0.join("three"), &home.places(), false, NOW).unwrap();
    let own = &report.left_out[2];
    assert!(
        own.contains("own files") && own.contains("format 99"),
        "{own}"
    );
    // A note of `run` that is there and cannot be read stops it.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let notes = home.0.join("data/run-days/sma.json");
        fs::set_permissions(&notes, PermissionsExt::from_mode(0o000)).unwrap();
        if fs::read(&notes).is_err() {
            let error = home.copy(false).unwrap_err();
            assert!(format!("{error:#}").contains("sma.json"), "{error:#}");
            assert!(!home.target().exists());
        }
    }
}

#[test]
fn without_any_data_there_is_no_copy() {
    let home = Home::new("nothing");
    let error = home.copy(false).unwrap_err().to_string();
    assert!(error.contains("nothing to copy"), "{error}");
    assert_eq!(fs::read_dir(home.0.join("elsewhere")).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn a_path_can_be_pasted_into_a_shell() {
    assert_eq!(quoted(Path::new("/a/b-1.x")), "/a/b-1.x");
    assert_eq!(quoted(Path::new("/a b/it's")), "'/a b/it'\\''s'");
}
