//! `vault check` as the user runs it. Offline.
#![cfg(unix)]

mod offline;

use chrono::NaiveDate;
use offline::offline;
use rust_decimal::Decimal;
use serde_json::Value;
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use stockwise_types::{Bar, InstrumentId, Price};
use stockwise_vault::{SegmentKind, Vault};

const HOUR_NS: i64 = 3_600 * 1_000_000_000;

struct Home(PathBuf);

impl Home {
    fn new(tag: &str) -> Self {
        let name = format!("stockwise-gaps-{tag}-{}", std::process::id());
        let home = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("tmp")).unwrap();
        Self(home)
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
        offline(&mut command)
            .args(args)
            .current_dir(&self.0)
            .env("HOME", &self.0)
            .env("TMPDIR", self.0.join("tmp"))
            .env_remove("STOCKWISE_DATA_DIR")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn fails(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(!out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stderr).unwrap()
    }

    fn data(&self) -> PathBuf {
        let data = if cfg!(target_os = "macos") {
            "Library/Application Support"
        } else {
            ".local/share"
        };
        self.0.join(data).join("stockwise")
    }

    /// Save made-up prices of the weekdays in March 2026 but those in `without`.
    fn save(&self, symbol: &str, without: &[u32]) {
        let vault = Vault::open(&self.data().join("vault")).unwrap();
        let id: InstrumentId = symbol.parse().unwrap();
        let price = |v: i64| Price::try_new(Decimal::from(v)).unwrap();
        let bars: Vec<Bar> = weekdays(without)
            .map(|day| day.and_hms_opt(0, 0, 0).unwrap().and_utc())
            .map(|day| day.timestamp_nanos_opt().unwrap())
            .map(|day_ns| Bar {
                instrument: id.clone(),
                open_ts_ns: day_ns + 14 * HOUR_NS,
                close_ts_ns: day_ns + 20 * HOUR_NS,
                open: price(100),
                high: price(101),
                low: price(99),
                close: price(100),
                volume: Decimal::ONE_THOUSAND,
            })
            .collect();
        vault.write_bars(&id, SegmentKind::Bars1d, &bars).unwrap();
    }

    /// Every file and folder, with its content, its rights and when it changed.
    fn state(&self) -> BTreeMap<PathBuf, (Vec<u8>, u32, i64, i64)> {
        let mut found = BTreeMap::new();
        let mut open = vec![self.data()];
        while let Some(path) = open.pop() {
            let about = std::fs::metadata(&path).unwrap();
            let mut bytes = Vec::new();
            if about.is_dir() {
                let inside = std::fs::read_dir(&path).unwrap();
                open.extend(inside.map(|e| e.unwrap().path()));
            } else {
                bytes = std::fs::read(&path).unwrap();
            }
            let what = (bytes, about.mode(), about.ctime(), about.ctime_nsec());
            found.insert(path, what);
        }
        found
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn weekdays(without: &[u32]) -> impl Iterator<Item = NaiveDate> {
    let days = (2..=31).filter(move |d| !without.contains(d) && !matches!((d - 1) % 7, 6 | 0));
    days.map(|d| NaiveDate::from_ymd_opt(2026, 3, d).unwrap())
}

#[test]
fn it_reads_everything_a_list_or_one_share_and_changes_no_file() {
    let home = Home::new("read");
    home.save("AAPL", &[11]);
    home.save("MSFT", &[]);
    home.save("BTC-USD", &[]);
    std::fs::write(home.0.join("mine.csv"), {
        let mut text = String::from("date,open,high,low,close,volume\n");
        for day in weekdays(&[11, 12]) {
            text.push_str(&format!("{day},100,101,99,100,5000\n"));
        }
        text
    })
    .unwrap();
    let import = ["vault", "import", "AAPL", "mine.csv"];
    home.ok(&[&import[..], &["--split-adjusted", "yes"]].concat());
    std::fs::write(home.0.join("list.txt"), "AAPL\nGOOG # not saved\n").unwrap();
    let before = home.state();

    let check = |more: &[&str]| home.ok(&[&["vault", "check"], more].concat());
    let missing = |json: &str| -> Vec<(String, usize)> {
        let json: Value = serde_json::from_str(json).unwrap();
        let symbols = json["symbols"].as_array().unwrap().iter();
        let found = symbols.map(|s| {
            let missing = s["missing_days"].as_array().unwrap().len();
            (s["instrument"].as_str().unwrap().to_string(), missing)
        });
        found.collect()
    };
    let row = |symbol: &str, days: usize| (format!("AUTO:{symbol}"), days);

    let text = check(&[]);
    assert!(text.contains("2026-03-11 (1 of 1 others traded)"), "{text}");
    let all = missing(&check(&["--json"]));
    // Coins trade at weekends too.
    assert_eq!(all, [row("AAPL", 1), row("BTC-USD", 8), row("MSFT", 0)]);
    assert_eq!(missing(&check(&["aapl", "--json"])), [row("AAPL", 1)]);
    let clean = check(&["MSFT"]);
    assert!(clean.contains("Nothing odd found"), "{clean}");
    assert!(clean.lines().count() <= 4, "{clean}");

    let list = check(&["--file", "list.txt", "--json"]);
    assert_eq!(missing(&list), [row("AAPL", 1)]);
    assert!(list.contains("AUTO:GOOG"), "{list}");
    assert_eq!(missing(&check(&["--own", "--json"])), [row("AAPL", 2)]);
    let csv = check(&["AAPL", "--own", "--csv"]);
    assert_eq!(csv.matches("AUTO:AAPL,missing_day,").count(), 2, "{csv}");

    let err = home.fails(&["vault", "check", "GOOG"]);
    assert!(err.contains("stockwise vault pull GOOG"), "{err}");
    let err = home.fails(&["vault", "check", "MSFT", "--own"]);
    assert!(err.contains("vault ls --own"), "{err}");

    assert!(before == home.state(), "something changed");
    let left = std::fs::read_dir(home.0.join("tmp")).unwrap().count();
    assert_eq!(left, 0, "a temporary folder is still there");
}

#[test]
fn it_does_not_create_a_vault() {
    let home = Home::new("none");
    let text = home.ok(&["vault", "check"]);
    assert!(text.contains("stockwise vault pull"), "{text}");
    home.ok(&["vault", "check", "--own"]);
    assert!(!home.data().join("vault").exists());
}
