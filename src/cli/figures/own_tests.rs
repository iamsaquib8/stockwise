use super::{FileRow, Own, Share, csv, number, read};
use chrono::NaiveDate;
use rust_decimal_macros::dec;
use std::path::PathBuf;
use stockwise_engine::{Figures, ShareFigures};
use stockwise_types::{Bar, InstrumentId, Price};

const DAY_NS: i64 = 86_400 * 1_000_000_000;

fn day(text: &str) -> NaiveDate {
    text.parse().unwrap()
}

fn rows(text: &str) -> Vec<FileRow> {
    let rows = text.lines().enumerate().map(|(n, line)| FileRow {
        number: n + 1,
        cells: line.split(',').map(String::from).collect(),
    });
    rows.collect()
}

fn loaded(text: &str) -> Own {
    let mut own = Own::default();
    own.add(
        read(&rows(text), "mine.csv", day("2026-12-31"))
            .unwrap()
            .lines,
    );
    own
}

fn refusal(text: &str) -> String {
    read(&rows(text), "mine.csv", day("2026-12-31"))
        .err()
        .unwrap()
        .to_string()
}

fn share<'a>(own: &'a Own, symbol: &str) -> &'a Share {
    own.of(&symbol.parse().unwrap()).unwrap()
}

/// What a rule sees of `AAA.NS` at the close of a day.
fn seen(own: &Own, name: &str, on: &str) -> Option<f64> {
    let id: InstrumentId = "AAA.NS".parse().unwrap();
    let price = Price::try_new(dec!(100)).unwrap();
    let open_ts_ns = i64::from(day(on).to_epoch_days()) * DAY_NS + DAY_NS / 8;
    let bar = Bar {
        instrument: id.clone(),
        open_ts_ns,
        close_ts_ns: open_ts_ns + DAY_NS / 4,
        open: price,
        high: price,
        low: price,
        close: price,
        volume: dec!(1),
    };
    let mut known = ShareFigures::without_dividends();
    share(own, "AAA.NS").tell(&mut known);
    let mut figures = Figures::default();
    figures.insert(id.clone(), known);
    figures.sourced(&id, name, &bar).map(|(value, _)| value)
}

#[test]
fn figures_count_from_the_day_after_they_were_published() {
    let own = loaded(
        "Symbol,Name,ROE,Revenue_Growth,market_cap,published,period_end\n\
         AAA.NS,Made Up,18%,0.25,5000000,2026-05-10,2026-03-31\n\
         AAA.NS,Made Up,20%,,6000000,2026-08-10,2026-06-30\n\
         BBB.NS,Other,-,n/a,,2026-08-10,\n",
    );
    assert_eq!(seen(&own, "roe", "2026-05-10"), None);
    assert_eq!(seen(&own, "roe", "2026-05-11"), Some(0.18));
    assert_eq!(seen(&own, "roe", "2026-08-11"), Some(0.2));
    // The later line has no growth, so the old one is over.
    assert_eq!(seen(&own, "revenue_growth", "2026-08-10"), Some(0.25));
    assert_eq!(seen(&own, "revenue_growth", "2026-08-11"), None);
    assert_eq!(seen(&own, "market_cap", "2026-08-11"), Some(6_000_000.0));
    assert!(share(&own, "BBB.NS").entries[0].figures.is_empty());
}

#[test]
fn without_a_day_the_past_stays_unknown() {
    let found = read(
        &rows("symbol,roe\nAAA.NS,0.2\n"),
        "mine.csv",
        day("2026-12-31"),
    )
    .unwrap();
    assert!(!found.dated);
    let own = loaded("symbol,roe\nAAA.NS,0.2\n");
    assert_eq!(seen(&own, "roe", "2026-12-31"), None);
    assert_eq!(seen(&own, "roe", "2027-01-01"), Some(0.2));
}

#[test]
fn a_second_file_adds_days_and_replaces_the_same_one() {
    let mut own = loaded("symbol,roe,published\nAAA.NS,0.1,2026-05-10\nAAA.NS,0.2,2026-08-10\n");
    let later =
        "symbol,roe,published,industry\nAAA.NS,0.3,2026-08-10,Paper\nFUND.NS,,2026-08-10,\n";
    own.add(
        read(&rows(later), "new.csv", day("2026-12-31"))
            .unwrap()
            .lines,
    );
    assert_eq!(seen(&own, "roe", "2026-06-01"), Some(0.1));
    assert_eq!(seen(&own, "roe", "2026-09-01"), Some(0.3));
    assert_eq!(share(&own, "AAA.NS").industry.as_deref(), Some("Paper"));
    let funds = loaded("symbol,kind\nFUND.NS,ETF\n");
    assert!(share(&funds, "FUND.NS").fund);
}

#[test]
fn a_file_with_a_mistake_is_not_loaded_at_all() {
    for (text, why) in [
        ("", "is empty"),
        ("name,roe\nA,1\n", "needs a column `symbol`"),
        ("symbol,name\nAAPL,A\n", "no column with a figure"),
        ("symbol,roe,ROE\nAAPL,1,2\n", "two columns `roe`"),
        ("symbol,roe\n", "no line with a symbol"),
        ("symbol,roe\nAAPL,0.1\n,0.2\n", "line 3: there is no symbol"),
        (
            "symbol,roe\nAAPL,much\n",
            "line 2: `roe`: has to be a number",
        ),
        (
            "symbol,roe,published\nAAPL,1,10/05/2026\n",
            "has to be a day such as",
        ),
        ("symbol,roe,published\nAAPL,1,2027-05-10\n", "in the future"),
        (
            "symbol,roe,published,period_end\nAAPL,1,2026-05-10,2026-06-30\n",
            "period ends after",
        ),
        ("symbol,roe,kind\nAAPL,1,bond\n", "`company` or `fund`"),
        (
            "symbol,roe\nAAPL,1\nAAPL,2\n",
            "AAPL is there twice for 2026-12-31",
        ),
    ] {
        let said = refusal(text);
        assert!(said.contains(why), "{text:?}: {said}");
    }
}

#[test]
fn numbers_are_read_as_people_write_them() {
    assert_eq!(number("15%").unwrap(), Some(0.15));
    assert_eq!(number("-2.5 %").unwrap(), Some(-0.025));
    assert_eq!(number("N/A").unwrap(), None);
    assert!(number("1,5").is_err());
}

#[test]
fn what_is_saved_comes_back_and_a_newer_file_is_refused() {
    let name = format!("stockwise-own-figures-{}", std::process::id());
    let dir: PathBuf = std::env::temp_dir().join(name);
    let path = dir.join("data/figures.json");
    assert_eq!(Own::open(&path).unwrap(), Own::default());
    let own = loaded("symbol,roe,published\nAAA.NS,0.1,2026-05-10\n");
    own.save(&path).unwrap();
    assert_eq!(Own::open(&path).unwrap(), own);
    std::fs::write(&path, r#"{"format":2,"shares":{}}"#).unwrap();
    assert!(
        Own::open(&path)
            .unwrap_err()
            .to_string()
            .contains("update stockwise")
    );
    std::fs::write(&path, "x").unwrap();
    assert!(
        Own::open(&path)
            .unwrap_err()
            .to_string()
            .contains("is damaged")
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_csv_has_a_line_also_for_a_fund() {
    let own = loaded("symbol,published,roe,kind\nAAA.NS,2026-05-10,0.2,\nFUND.NS,,,etf");
    let out = csv(&own);
    let lines: Vec<&str> = out.lines().skip(1).collect();
    assert_eq!(
        lines,
        [
            "AUTO:AAA.NS,false,,2026-05-10,,mine.csv,,,0.2,,,,",
            "AUTO:FUND.NS,true,,,,,,,,,,,",
        ]
    );
    let columns = out.lines().next().unwrap().split(',').count();
    assert!(lines.iter().all(|line| line.split(',').count() == columns));
}

#[test]
fn a_damaged_file_stops_only_rules_that_look_at_companies() {
    let name = format!("stockwise-own-damaged-{}.json", std::process::id());
    let path = std::env::temp_dir().join(name);
    std::fs::write(&path, "no json").unwrap();
    let spec = |rule: &str| {
        let text = format!("name='x'\nkind='rebalance'\nevery='month'\nhold_if=['{rule}']");
        stockwise_engine::TomlStrategySpec::from_toml(&text).unwrap()
    };
    for rule in ["close > sma(50)", "dividend_yield > 0.02"] {
        assert_eq!(
            Own::needed_at(&path, [&spec(rule)]).unwrap(),
            Own::default()
        );
    }
    let refused = Own::needed_at(&path, [&spec("close > 1"), &spec("roe > 0.1")]);
    std::fs::remove_file(&path).unwrap();
    assert!(refused.unwrap_err().to_string().contains("is damaged"));
}

#[test]
fn transitioning_company_to_fund_clears_old_entries() {
    let mut own = loaded("symbol,roe,published\nAAA.NS,0.2,2026-05-10\n");
    assert_eq!(share(&own, "AAA.NS").entries.len(), 1);
    let as_fund = "symbol,published,kind\nAAA.NS,,fund\n";
    own.add(
        read(&rows(as_fund), "fund.csv", day("2026-12-31"))
            .unwrap()
            .lines,
    );
    assert!(share(&own, "AAA.NS").fund);
    assert!(share(&own, "AAA.NS").entries.is_empty());
    assert_eq!(seen(&own, "roe", "2026-06-01"), None);
}

#[test]
fn blank_published_on_company_row_is_rejected_when_column_exists() {
    let said = refusal("symbol,roe,published\nAAA.NS,0.2,\n");
    assert!(said.contains("`published` is missing"), "{said}");
}

#[test]
fn format_zero_is_rejected_and_damaged_json_includes_parse_error() {
    let name = format!("stockwise-own-fmt0-{}.json", std::process::id());
    let path = std::env::temp_dir().join(name);
    std::fs::write(&path, r#"{"format":0,"shares":{}}"#).unwrap();
    let err = Own::open(&path).unwrap_err().to_string();
    assert!(err.contains("format version 0"), "{err}");
    std::fs::write(&path, "{").unwrap();
    let err = Own::open(&path).unwrap_err().to_string();
    assert!(err.contains("is damaged (") && err.contains("EOF"), "{err}");
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn save_failure_cleans_up_temp_file() {
    let name = format!("stockwise-own-rename-fail-{}", std::process::id());
    let dir = std::env::temp_dir().join(name);
    let path = dir.join("figures.json");
    // Creating a directory at the destination makes rename fail cleanly.
    std::fs::create_dir_all(&path).unwrap();
    let own = loaded("symbol,roe,published\nAAA.NS,0.1,2026-05-10\n");
    assert!(own.save(&path).is_err());
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    assert!(!tmp.exists(), "temp file should be cleaned up on failure");
    std::fs::remove_dir_all(&dir).unwrap();
}
