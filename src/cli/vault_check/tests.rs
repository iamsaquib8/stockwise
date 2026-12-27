use super::*;
use rust_decimal_macros::dec;
use std::fs;
use stockwise_types::{Price, QuoteUnit};
use stockwise_vault::{OwnPrices, Vault};

struct Folder(PathBuf);

impl Folder {
    fn new(tag: &str) -> Self {
        let name = format!("stockwise-vault-check-{tag}-{}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }

    fn save(&self, symbol: &str, bars: &[Bar]) {
        let vault = Vault::open(&self.0).unwrap();
        vault
            .write_bars(&id(symbol), SegmentKind::Bars1d, bars)
            .unwrap();
    }

    fn save_own(&self, symbol: &str, bars: &[Bar]) {
        let own = OwnPrices::open(&self.0).unwrap();
        own.replace(&id(symbol), SegmentKind::Bars1d, bars, true)
            .unwrap();
    }

    fn check(&self, asked: &[&str]) -> Report {
        let asked: Vec<_> = asked.iter().map(|s| id(s)).collect();
        check(&self.0, Some(&asked), false, day("2026-12-24")).unwrap()
    }

    fn one(&self, symbol: &str) -> Checked {
        self.check(&[symbol]).symbols.pop().unwrap()
    }

    fn file(&self, symbol: &str, month: &str) -> PathBuf {
        let folder = self.0.join("segments/AUTO").join(symbol);
        folder.join("bars_1d").join(format!("{month}.swv"))
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn id(symbol: &str) -> InstrumentId {
    let id: InstrumentId = symbol.parse().unwrap();
    // As the price feed names it.
    if id.currency_from_feed() {
        return id.with_unit(QuoteUnit::from_feed("GBp").unwrap());
    }
    id
}

fn day(text: &str) -> NaiveDate {
    text.parse().unwrap()
}

fn price(value: Decimal) -> Price {
    Price::try_new(value).unwrap()
}

/// A bar that opens at `open` and closes at `close`, in the hours of the exchange.
fn bar(symbol: &str, on: NaiveDate, open: Decimal, close: Decimal) -> Bar {
    let id = id(symbol);
    let number = i64::from(on.to_epoch_days());
    let session = hours::session_ns(&id, number).unwrap_or_else(|| {
        let start = hours::day_start_ns(&id, number);
        start..start + 1_000_000_000
    });
    Bar {
        instrument: id,
        open_ts_ns: session.start,
        close_ts_ns: session.end,
        open: price(open),
        high: price(open.max(close) + dec!(0.5)),
        low: price(open.min(close) - dec!(0.5)),
        close: price(close),
        volume: dec!(1000),
    }
}

/// Bars at 100 of every day from `from` to `to` but those in `without`; of weekdays only, unless it is a coin.
fn bars(symbol: &str, from: &str, to: &str, without: &[&str]) -> Vec<Bar> {
    let last = day(to);
    let is_coin = id(symbol).is_crypto_pair();
    day(from)
        .iter_days()
        .take_while(|on| *on <= last)
        .filter(|on| is_coin || is_weekday(*on))
        .filter(|on| !without.contains(&on.to_string().as_str()))
        .map(|on| bar(symbol, on, dec!(100), dec!(100)))
        .collect()
}

/// The same bar without volume and without a move.
fn idle(mut bar: Bar) -> Bar {
    (bar.open, bar.high, bar.low) = (bar.close, bar.close, bar.close);
    bar.volume = Decimal::ZERO;
    bar
}

fn missing_days(checked: &Checked) -> Vec<String> {
    let days = checked.missing_days.iter();
    days.map(|m| m.day.to_string()).collect()
}

#[test]
fn a_day_on_which_others_traded_is_missing_and_a_holiday_is_not() {
    let folder = Folder::new("missing");
    // 6 March is a holiday for all.
    let (from, to) = ("2026-03-02", "2026-03-20");
    folder.save(
        "AAPL",
        &bars("AAPL", from, to, &["2026-03-06", "2026-03-11"]),
    );
    folder.save("MSFT", &bars("MSFT", from, to, &["2026-03-06"]));
    folder.save("^GSPC", &bars("^GSPC", from, to, &["2026-03-06"]));
    // Another market says nothing about this one.
    folder.save("SAP.DE", &bars("SAP.DE", from, to, &[]));

    let apple = folder.one("AAPL");
    assert_eq!(
        (apple.first_day, apple.last_day, apple.days),
        (Some(day(from)), Some(day(to)), 13)
    );
    let missing = Missing {
        day: day("2026-03-11"),
        traded: 2,
        compared: 2,
        recent: false,
    };
    assert_eq!(apple.missing_days, [missing]);
    assert_eq!((apple.compared_with, apple.weekdays_not_compared), (2, 0));
    assert!(folder.one("MSFT").is_clean());

    let text = show::human(&folder.check(&["AAPL"]));
    assert!(
        text.contains("No price saved: 1 day: 2026-03-11 (2 of 2 others traded)"),
        "{text}"
    );
    assert!(!text.contains("2026-03-06"), "{text}");
    assert!(!text.to_lowercase().contains("error"), "{text}");
}

#[test]
fn an_index_alone_shows_a_missing_day() {
    let folder = Folder::new("index");
    let without = ["2026-03-10"];
    let share = bars("INFY.NS", "2026-03-02", "2026-03-20", &without);
    folder.save("INFY.NS", &share);
    // An index has no volume, but it moves.
    let mut index = bars("^NSEI", "2026-03-02", "2026-03-20", &[]);
    index.iter_mut().for_each(|b| b.volume = Decimal::ZERO);
    folder.save("^NSEI", &index);
    assert_eq!(missing_days(&folder.one("INFY.NS")), without);
    assert!(folder.one("^NSEI").is_clean());
}

#[test]
fn a_holiday_that_the_source_lists_with_the_old_price_proves_nothing() {
    let folder = Folder::new("idle");
    let holiday = "2026-03-10";
    let (from, to) = ("2026-03-02", "2026-03-20");
    folder.save("INFY.NS", &bars("INFY.NS", from, to, &[holiday]));
    let mut listed = bars("TCS.NS", from, to, &[]);
    let at = listed
        .iter()
        .position(|b| hours::session_date(&b.instrument, b.open_ts_ns) == day(holiday));
    let at = at.unwrap();
    listed[at] = idle(listed[at].clone());
    folder.save("TCS.NS", &listed);
    assert!(folder.one("INFY.NS").is_clean());
    // The day itself is odd where it was saved.
    assert_eq!(folder.one("TCS.NS").days_without_volume, [day(holiday)]);
}

#[test]
fn a_share_alone_has_nothing_to_compare_with() {
    let folder = Folder::new("alone");
    let without = ["2026-03-10", "2026-03-11"];
    folder.save(
        "VOD.L",
        &bars("VOD.L", "2026-03-02", "2026-03-20", &without),
    );
    folder.save("AAPL", &bars("AAPL", "2026-03-02", "2026-03-20", &[]));
    let checked = folder.one("VOD.L");
    assert_eq!(checked.missing_days, []);
    assert_eq!(
        (checked.compared_with, checked.weekdays_not_compared),
        (0, 2)
    );
    let text = show::human(&folder.check(&["VOD.L"]));
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        text.contains("No other saved symbol of its market to compare with"),
        "{text}"
    );
    assert!(
        text.contains("2 weekdays without a price could not be compared"),
        "{text}"
    );
    assert!(!text.contains("No price saved"), "{text}");
}

#[test]
fn a_time_before_the_others_is_not_compared() {
    let folder = Folder::new("before");
    let without = ["2026-03-04", "2026-03-18"];
    folder.save("AAPL", &bars("AAPL", "2026-03-02", "2026-03-27", &without));
    // Listed later. That is no gap.
    folder.save("MSFT", &bars("MSFT", "2026-03-16", "2026-03-27", &[]));
    let apple = folder.one("AAPL");
    assert_eq!(missing_days(&apple), ["2026-03-18"]);
    assert_eq!((apple.compared_with, apple.weekdays_not_compared), (1, 1));
    assert!(folder.one("MSFT").is_clean());
}

#[test]
fn two_shares_that_miss_the_same_day_hide_it_and_the_number_compared_is_told() {
    let folder = Folder::new("both");
    for symbol in ["AAPL", "MSFT"] {
        let without = ["2026-03-11"];
        folder.save(symbol, &bars(symbol, "2026-03-02", "2026-03-20", &without));
    }
    let text = show::human(&folder.check(&["AAPL"]));
    assert!(
        text.contains("Nothing odd found. Compared with 1 other"),
        "{text}"
    );
}

#[test]
fn a_split_that_nobody_corrected_is_a_jump_and_a_crash_during_the_day_is_not() {
    let folder = Folder::new("split");
    let mut split = bars("INFY.NS", "2026-03-02", "2026-03-20", &[]);
    for bar in &mut split[6..] {
        for field in [&mut bar.open, &mut bar.high, &mut bar.low, &mut bar.close] {
            *field = price(field.as_decimal() / dec!(2));
        }
    }
    folder.save("INFY.NS", &split);
    let jump = Jump {
        before: day("2026-03-09"),
        day: day("2026-03-10"),
        change_percent: dec!(-50),
    };
    assert_eq!(folder.one("INFY.NS").jumps, [jump]);
    let text = show::human(&folder.check(&["INFY.NS"]));
    assert!(
        text.contains("2026-03-10, close 50% below the one of 2026-03-09"),
        "{text}"
    );

    let mut crash = bars("TCS.NS", "2026-03-02", "2026-03-20", &[]);
    crash[6] = bar("TCS.NS", day("2026-03-10"), dec!(99), dec!(70));
    for bar in &mut crash[7..] {
        for field in [&mut bar.open, &mut bar.high, &mut bar.low, &mut bar.close] {
            *field = price(field.as_decimal() * dec!(0.7));
        }
    }
    folder.save("TCS.NS", &crash);
    assert_eq!(folder.one("TCS.NS").jumps, []);
}

#[test]
fn a_price_after_a_long_hole_is_no_jump() {
    let folder = Folder::new("hole");
    let mut share = bars("AAPL", "2026-03-02", "2026-03-06", &[]);
    share.push(bar("AAPL", day("2026-05-04"), dec!(200), dec!(200)));
    folder.save("AAPL", &share);
    let checked = folder.one("AAPL");
    assert_eq!(checked.jumps, []);
    assert_eq!(checked.weekdays_not_compared, 40);
}

#[test]
fn a_fund_without_any_volume_is_said_once() {
    let folder = Folder::new("fund");
    let mut fund = bars("0P0000XVAA.BO", "2026-03-02", "2026-03-06", &[]);
    fund.iter_mut().for_each(|b| b.volume = Decimal::ZERO);
    folder.save("0P0000XVAA.BO", &fund);
    let checked = folder.one("0P0000XVAA.BO");
    assert!(checked.is_clean() && !checked.has_volume);
    let text = show::human(&folder.check(&["0P0000XVAA.BO"]));
    assert!(text.contains("No day has a volume"), "{text}");
}

#[test]
fn prices_that_end_before_those_of_the_others() {
    let folder = Folder::new("ends");
    folder.save("AAPL", &bars("AAPL", "2026-03-02", "2026-03-13", &[]));
    folder.save(
        "MSFT",
        &bars("MSFT", "2026-03-02", "2026-03-20", &["2026-03-18"]),
    );
    let ends = EndsEarly {
        others_last_day: day("2026-03-20"),
        days: 4,
    };
    let apple = folder.one("AAPL");
    assert_eq!(apple.ends_early, Some(ends));
    assert_eq!(apple.missing_days, []);
    assert_eq!(folder.one("MSFT").ends_early, None);
}

#[test]
fn a_day_of_the_last_week_can_still_come() {
    let folder = Folder::new("recent");
    let without = ["2026-12-15", "2026-12-21"];
    folder.save("AAPL", &bars("AAPL", "2026-12-01", "2026-12-23", &without));
    folder.save("MSFT", &bars("MSFT", "2026-12-01", "2026-12-23", &[]));
    let recent = folder.one("AAPL").missing_days;
    let recent: Vec<bool> = recent.iter().map(|m| m.recent).collect();
    assert_eq!(recent, [false, true]);
    let text = show::human(&folder.check(&["AAPL"]));
    assert!(text.contains("can still come"), "{text}");
}

#[test]
fn a_session_in_sydney_belongs_to_the_day_it_closes_on() {
    let folder = Folder::new("sydney");
    // In summer it opens on the evening before in UTC, also on the first of a month.
    let without = ["2026-02-02", "2026-02-11"];
    folder.save(
        "BHP.AX",
        &bars("BHP.AX", "2026-01-27", "2026-02-20", &without),
    );
    folder.save("CBA.AX", &bars("CBA.AX", "2026-01-27", "2026-02-20", &[]));
    let checked = folder.one("BHP.AX");
    assert_eq!(missing_days(&checked), without);
    assert_eq!(checked.first_day, Some(day("2026-01-27")));
    assert!(folder.one("CBA.AX").is_clean());
    let first = NaiveDate::from_ymd_opt(2026, 5, 1).unwrap();
    assert_eq!(utc_month(&id("BHP.AX"), first), "2026-05");
    let summer = NaiveDate::from_ymd_opt(2027, 1, 1).unwrap();
    assert_eq!(utc_month(&id("BHP.AX"), summer), "2026-12");
}

#[test]
fn coins_trade_every_day_and_need_no_comparison() {
    let folder = Folder::new("coins");
    // A Saturday.
    let without = ["2026-03-07"];
    folder.save(
        "BTC-USD",
        &bars("BTC-USD", "2026-03-02", "2026-03-15", &without),
    );
    let checked = folder.one("BTC-USD");
    assert_eq!(missing_days(&checked), without);
    assert_eq!(
        (checked.compared_with, checked.weekdays_not_compared),
        (0, 0)
    );
    let text = show::human(&folder.check(&["BTC-USD"]));
    assert!(
        text.contains("No price saved: 1 day: 2026-03-07\n"),
        "{text}"
    );
    assert!(!text.contains("compare"), "{text}");
}

#[test]
fn own_prices_are_compared_with_downloaded_ones_and_not_the_other_way_round() {
    let folder = Folder::new("own");
    let (from, to) = ("2026-03-02", "2026-03-20");
    folder.save_own("AAPL", &bars("AAPL", from, to, &["2026-03-11"]));
    folder.save_own("VOO", &bars("VOO", from, to, &["2026-03-11", "2026-03-12"]));
    folder.save("AAPL", &bars("AAPL", from, "2026-03-13", &["2026-03-10"]));

    let report = check(&folder.0, None, true, day("2026-12-24")).unwrap();
    assert_eq!(report.source, "own");
    let found: Vec<_> = report
        .symbols
        .iter()
        .map(|c| (c.instrument.symbol(), missing_days(c), c.compared_with))
        .collect();
    let both = vec!["2026-03-11".to_string(), "2026-03-12".to_string()];
    let expected = [("AAPL", both[..1].to_vec(), 2), ("VOO", both, 2)];
    assert_eq!(found, expected);
    let text = show::human(&report);
    assert!(
        text.contains("`stockwise vault import` and `--replace`"),
        "{text}"
    );

    let downloaded = folder.one("AAPL");
    assert_eq!((downloaded.compared_with, downloaded.ends_early), (0, None));
    assert_eq!(folder.check(&["VOO"]).not_saved, ["AUTO:VOO"]);
}

#[test]
fn a_damaged_month_is_not_counted_as_missing_days() {
    let folder = Folder::new("damaged");
    folder.save(
        "AAPL",
        &bars("AAPL", "2026-02-02", "2026-04-30", &["2026-02-10"]),
    );
    folder.save("MSFT", &bars("MSFT", "2026-02-02", "2026-04-30", &[]));
    let file = folder.file("AAPL", "2026-03");
    let mut bytes = fs::read(&file).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&file, &bytes).unwrap();
    let checked = folder.one("AAPL");
    assert_eq!(missing_days(&checked), ["2026-02-10"]);
    assert_eq!(checked.unreadable_months.len(), 1);
    assert_eq!(checked.unreadable_months[0].month, "2026-03");
    // Also when it is the last one, or the only one that is left.
    fs::remove_file(folder.file("AAPL", "2026-04")).unwrap();
    let checked = folder.one("AAPL");
    assert_eq!(
        (checked.ends_early, checked.unreadable_months.len()),
        (None, 2)
    );
    fs::remove_file(folder.file("AAPL", "2026-02")).unwrap();
    let checked = folder.one("AAPL");
    assert_eq!(
        (checked.first_day, checked.unreadable_months.len()),
        (None, 3)
    );
    let text = show::human(&folder.check(&["AAPL"]));
    assert!(text.contains("stockwise vault verify"), "{text}");
}

/// Every file and folder below `folder`, with what can change of it.
#[cfg(unix)]
fn state(folder: &Path) -> BTreeMap<PathBuf, (Vec<u8>, u32, SystemTime, i64, i64)> {
    use std::os::unix::fs::MetadataExt;
    let mut found = BTreeMap::new();
    let mut open = vec![folder.to_path_buf()];
    while let Some(path) = open.pop() {
        let about = fs::metadata(&path).unwrap();
        let mut bytes = Vec::new();
        if about.is_dir() {
            open.extend(fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
        } else {
            bytes = fs::read(&path).unwrap();
        }
        let changed = (about.ctime(), about.ctime_nsec());
        let what = (
            bytes,
            about.mode(),
            about.modified().unwrap(),
            changed.0,
            changed.1,
        );
        found.insert(path, what);
    }
    found
}

/// A vault as an older version left it: other names for a share, an index without two of its columns, and
/// files that others may read. Opening it the usual way changes all of that.
#[cfg(unix)]
#[test]
fn an_old_vault_is_read_and_nothing_in_it_changes() {
    use std::os::unix::fs::PermissionsExt;
    let folder = Folder::new("old");
    folder.save(
        "INFY.NS",
        &bars("INFY.NS", "2026-03-02", "2026-03-20", &["2026-03-11"]),
    );
    folder.save("TCS.NS", &bars("TCS.NS", "2026-03-02", "2026-03-20", &[]));
    let index = folder.0.join("catalog.db");
    let db = rusqlite::Connection::open(&index).unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys = OFF;
         UPDATE instruments SET venue = 'NSE', symbol = 'INFY' WHERE symbol = 'INFY.NS';
         UPDATE segments SET venue = 'NSE', symbol = 'INFY' WHERE symbol = 'INFY.NS';
         ALTER TABLE segments DROP COLUMN price_scale;
         ALTER TABLE segments DROP COLUMN qty_scale;
         DROP TABLE merged_names;",
    )
    .unwrap();
    drop(db);
    fs::set_permissions(&index, fs::Permissions::from_mode(0o644)).unwrap();
    let file = folder.file("TCS.NS", "2026-03");
    fs::set_permissions(file, fs::Permissions::from_mode(0o644)).unwrap();

    let before = state(&folder.0);
    let checked = folder.one("INFY.NS");
    assert_eq!(
        (checked.days, missing_days(&checked)),
        (14, vec!["2026-03-11".into()])
    );
    assert!(
        check(&folder.0, None, true, day("2026-12-24"))
            .unwrap()
            .symbols
            .is_empty()
    );
    assert!(before == state(&folder.0), "something changed");

    // The test would notice: this is what opening does.
    drop(Vault::open(&folder.0).unwrap());
    assert!(before != state(&folder.0));
    assert_eq!(folder.one("INFY.NS").days, 14);
}

/// What another program saved a moment ago is still beside the index, and counts.
#[cfg(unix)]
#[test]
fn an_index_that_is_open_elsewhere_is_read_whole_and_not_changed() {
    let folder = Folder::new("in-use");
    let vault = Vault::open(&folder.0).unwrap();
    let saved = bars("AAPL", "2026-03-02", "2026-03-20", &[]);
    vault
        .write_bars(&id("AAPL"), SegmentKind::Bars1d, &saved)
        .unwrap();
    assert!(fs::metadata(folder.0.join("catalog.db-wal")).unwrap().len() > 0);
    let before = state(&folder.0);
    assert_eq!(folder.one("AAPL").days, 15);
    assert!(before == state(&folder.0), "something changed");
}

#[test]
fn a_folder_without_prices_stays_as_it_is() {
    let folder = Folder::new("empty");
    let root = folder.0.join("vault");
    let report = check(&root, None, false, day("2026-12-24")).unwrap();
    assert!(show::human(&report).contains("stockwise vault pull"));
    assert!(!root.exists());
}

#[test]
fn json_and_csv_have_the_same_facts() {
    let folder = Folder::new("formats");
    let mut share = bars(
        "AAPL",
        "2026-02-02",
        "2026-03-18",
        &["2026-02-03", "2026-03-11"],
    );
    let last = share.len() - 1;
    share[last - 1] = idle(share[last - 1].clone());
    share[last] = bar("AAPL", day("2026-03-18"), dec!(10), dec!(10));
    folder.save("AAPL", &share);
    folder.save("MSFT", &bars("MSFT", "2026-03-02", "2026-03-20", &[]));

    let report = folder.check(&["AAPL", "GOOG"]);
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "source": "downloaded",
            "symbols": [{
                "instrument": "AUTO:AAPL",
                "first_day": "2026-02-02",
                "last_day": "2026-03-18",
                "days": 31,
                "compared_with": 1,
                "missing_days": [
                    {"day": "2026-03-11", "traded": 1, "compared": 1, "recent": false},
                ],
                "weekdays_not_compared": 1,
                "jumps": [
                    {"before": "2026-03-17", "day": "2026-03-18", "change_percent": "-90"},
                ],
                "days_without_volume": ["2026-03-17"],
                "has_volume": true,
                "ends_early": {"others_last_day": "2026-03-20", "days": 2},
                "unreadable_months": [],
            }],
            "not_saved": ["AUTO:GOOG"],
        })
    );
    let expected = "\
instrument,finding,from,to,days,compared_with,traded,change_percent,recent,reason
AUTO:AAPL,saved,2026-02-02,2026-03-18,31,1,,,,
AUTO:AAPL,missing_day,2026-03-11,2026-03-11,1,1,1,,false,
AUTO:AAPL,weekdays_not_compared,,,1,0,,,,
AUTO:AAPL,jump,2026-03-17,2026-03-18,,,,-90,,
AUTO:AAPL,no_volume,2026-03-17,2026-03-17,1,,,,,
AUTO:AAPL,ends_early,2026-03-18,2026-03-20,2,,,,,
AUTO:GOOG,not_saved,,,0,,,,,
";
    assert_eq!(show::csv(&report), expected);
}

#[test]
fn long_lists_are_cut_in_the_text_only() {
    let folder = Folder::new("long");
    let odd: Vec<String> = (2..=28)
        .step_by(2)
        .map(|d| format!("2026-04-{d:02}"))
        .collect();
    let odd: Vec<&str> = odd.iter().map(String::as_str).collect();
    folder.save("AAPL", &bars("AAPL", "2026-04-01", "2026-06-30", &odd));
    folder.save("MSFT", &bars("MSFT", "2026-04-01", "2026-06-30", &[]));
    let report = folder.check(&["AAPL"]);
    let missing = report.symbols[0].missing_days.len();
    assert_eq!(missing, 10);
    let text = show::human(&report);
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(text.contains("; and 2 more days"), "{text}");
    assert_eq!(show::csv(&report).matches("missing_day").count(), missing);
}
