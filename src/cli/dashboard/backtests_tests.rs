use super::*;
use crate::cli::dashboard::backtests::{Numbers, read};
use crate::cli::dashboard::facts::tests::{config, rows, see};
use crate::cli::dashboard::list::tests::when_hidden;
use crate::cli::dashboard::page::tests::text;
use crate::cli::dashboard::strategies::tests::bars;
use crate::cli::run_compare::tests::contents;
use rust_decimal_macros::dec;
use std::path::PathBuf;
use stockwise_engine::benchmark::assess;
use stockwise_engine::{
    CostModel, DividendSet, FillModel, FillTiming, ReplayConfig, TestEntry, TestLog, TestedAs,
    TomlStrategySpec, run_cpcv, run_replay,
};
use stockwise_types::{Bar, Currency, InstrumentId, MarketEvent, Money, RiskLimits};
use stockwise_venues::history::session_date;

/// 10 June 2026.
const AT: i64 = 1_781_100_000;

/// A real backtest of the strategy `rules` on `prices`, as `backtest` notes it in `log`.
pub(crate) fn make(
    log: &TestLog,
    rules: &str,
    prices: &[Vec<Bar>],
    index: Option<Vec<Bar>>,
    checked: bool,
    at: i64,
) -> TestEntry {
    let ids: Vec<InstrumentId> = prices.iter().map(|b| b[0].instrument.clone()).collect();
    let spec: TomlStrategySpec = toml::from_str(rules).unwrap();
    let spec = spec.with_symbols(&ids);
    let mut all: Vec<Bar> = prices.iter().flatten().cloned().collect();
    all.sort_by_key(|bar| bar.close_ts_ns);
    let day = |bar: &Bar| session_date(&bar.instrument, bar.open_ts_ns);
    let period = (day(&all[0]), day(&all[all.len() - 1]));
    let events: Vec<MarketEvent> = all.into_iter().map(MarketEvent::Bar).collect();
    let config = ReplayConfig {
        initial_cash: Money::new(dec!(250000), Currency::INR),
        cost_model: CostModel::none(),
        risk_limits: RiskLimits {
            max_order_notional: dec!(1000000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(1000000),
            kill_switch_armed: false,
        },
        allow_short: false,
        fill_timing: FillTiming::default(),
        fill_model: FillModel::Fixed,
        dividends: DividendSet::default(),
    };
    let result = run_replay(spec.clone().build().unwrap().as_mut(), &events, &config).unwrap();
    let index = index.ok_or_else(|| "no index".to_string());
    let assessment = assess(&result, &events, &config, index, 0, 0, Vec::new()).unwrap();
    let pbo = checked.then(|| run_cpcv(&spec, &[], &events, &config).unwrap().pbo.pbo);
    let names: Vec<String> = ids
        .iter()
        .map(|id| crate::cli::report::short(&id.to_string()))
        .collect();
    let command = format!(
        "stockwise backtest ./{}.toml --symbols {} --cash 250000",
        result.strategy,
        names.join(",")
    );
    let tested = TestedAs {
        at,
        by: "cli",
        symbols: &ids,
        period: (period.0.to_string(), period.1.to_string()),
        resolution: "1d",
        source: "yahoo",
        command: Some(command),
    };
    let entry = TestEntry::new(&spec, &result, &assessment, &config, tested).with_pbo(pbo);
    log.add(std::slice::from_ref(&entry)).unwrap();
    let notes = vec!["The symbols were chosen today".to_string()];
    let curves = TestCurves::new(&result, &assessment, &events, notes);
    log.save_curves(&entry, &curves).unwrap();
    entry
}

pub(crate) fn cross(name: &str, fast: u32, slow: u32, size: &str) -> String {
    format!("name = \"{name}\"\nkind = \"sma_cross\"\nfast = {fast}\nslow = {slow}\n{size}\n")
}

struct Saved {
    dir: PathBuf,
    log: TestLog,
}

impl Drop for Saved {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn empty(tag: &str) -> Saved {
    let dir = std::env::temp_dir().join(format!("sw-backtests-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let log = TestLog::beside(&dir.join("paper.db"));
    Saved { dir, log }
}

/// Two tests on one share, and one on another.
pub(crate) fn three(log: &TestLog) -> [TestEntry; 3] {
    let index = || Some(bars("^NSEI", 300));
    let (tcs, itc) = (bars("TCS.NS", 300), bars("ITC.NS", 300));
    let whole = "size = \"90%\"";
    [
        make(
            log,
            &cross("quick", 3, 8, whole),
            std::slice::from_ref(&tcs),
            index(),
            true,
            AT,
        ),
        make(
            log,
            &cross("slow", 5, 20, "order_qty = \"37\""),
            &[tcs],
            index(),
            false,
            AT + 60,
        ),
        make(
            log,
            &cross("other", 3, 8, whole),
            &[itc],
            None,
            false,
            AT + 120,
        ),
    ]
}

fn page(log: &TestLog, opened: &str) -> String {
    let opened = match opened {
        "" => Opened::default(),
        some => Opened::parse(some).unwrap(),
    };
    let shelf = read(log, &mut Numbers::default(), opened).map_err(|err| err.to_string());
    backtests(&see(&config(), &rows()), &shelf, opened, true)
}

/// The cells of each row of the list.
fn lines(html: &str) -> Vec<Vec<String>> {
    let list = html.split("class=\"shares saved\"").nth(1).unwrap();
    let body = list
        .split("<tbody>")
        .nth(1)
        .unwrap()
        .split("</tbody>")
        .next()
        .unwrap();
    let rows = body.split("<tr>").skip(1);
    rows.map(|row| {
        row.split("<td")
            .skip(1)
            .map(|cell| text(&format!("<td{cell}")))
            .collect()
    })
    .collect()
}

#[test]
fn an_address_has_one_number_or_two_different_ones() {
    let one = Opened {
        first: Some(3),
        second: None,
    };
    let two = Opened {
        first: Some(3),
        second: Some(12),
    };
    for (query, want) in [("n=3", one), ("n=3&m=12", two)] {
        assert_eq!(Opened::parse(query), Some(want));
        assert_eq!(want.address(), format!("backtests?{query}"));
    }
    assert_eq!(Opened::default().address(), "backtests");
    for query in [
        "",
        "n=",
        "n=0",
        "n=x",
        "n=-1",
        "n=+1",
        "n=1234567",
        "m=1",
        "n=1&",
        "n=1&m=",
        "n=1&m=1",
        "n=1&m=2&m=3",
        "n=1&n=2",
        "m=2&n=1",
        "n=../tested.jsonl",
    ] {
        assert_eq!(Opened::parse(query), None, "{query}");
    }
}

/// The list has the numbers of `stockwise tested`, and no other ones.
#[test]
fn the_list_has_the_numbers_of_the_command() {
    let saved = empty("list");
    let entries = three(&saved.log);
    let html = page(&saved.log, "");
    let rows = lines(&html);
    assert_eq!(rows.len(), 3);
    // The newest first, whatever it returned.
    for (row, entry) in rows.iter().zip(entries.iter().rev()) {
        let results = entry.results.as_ref().unwrap();
        assert!(row[0].contains(&entry.strategy), "{row:?}");
        for (cell, value) in [
            (&row[1], results.return_pct),
            (&row[2], results.hold_pct.unwrap()),
            (&row[4], results.drawdown_pct.unwrap()),
        ] {
            assert!(
                cell.contains(&format!("{:.2}%", value.abs())),
                "{row:?} {value}"
            );
        }
        let gap = apart(results.return_pct, results.hold_pct.unwrap());
        assert!(
            row[3].contains(&format!("{:.2}", gap.abs())),
            "{row:?} {gap}"
        );
        assert!(row[5].contains(&results.trades.to_string()), "{row:?}");
    }
    let pbo = entries[0].results.as_ref().unwrap().pbo.unwrap();
    assert!(
        rows[2][6].contains(&format!("{:.0}%", pbo * 100.0)),
        "{rows:?}"
    );
    assert!(rows[1][6].contains("not checked"), "{rows:?}");
    let beat = entries.iter().filter(|entry| {
        let results = entry.results.as_ref().unwrap();
        apart(results.return_pct, results.hold_pct.unwrap()) > dec!(0)
    });
    let words = text(&html);
    let want = match beat.count() {
        0 => "None of your 3 saved backtests beat holding.".to_string(),
        n => format!("{n} of your 3 saved backtests beat holding."),
    };
    assert!(words.contains(&want), "{words}");
    assert!(
        words.contains("3 backtests with 3 different settings"),
        "{words}"
    );
}

#[test]
fn an_open_test_says_first_whether_it_beat_holding_and_what_luck_can_do() {
    let saved = empty("one");
    let entries = three(&saved.log);
    let html = page(&saved.log, "n=1");
    let curves = saved.log.curves(&entries[0]).unwrap();
    let words = text(&html);
    let at = |what: &str| {
        words
            .find(what)
            .unwrap_or_else(|| panic!("{what} is not in {words}"))
    };
    let chart = at("How far below its best day");
    for what in [
        "points",
        "of the checks, the settings that looked best",
        "You tested 2 settings on this symbol",
        "Nifty 50 without dividends",
    ] {
        assert!(at(what) < chart, "{what}");
    }
    // The chart ends at the return, and its table has the day of the largest fall.
    let results = entries[0].results.as_ref().unwrap();
    for value in [results.return_pct, -results.drawdown_pct.unwrap()] {
        let value = plain(value);
        let tables = html.split("class=\"as-table\"").skip(1);
        assert!(tables.into_iter().any(|t| t.contains(&value)), "{value}");
    }
    // Every month of the test, as in the report of `backtest`.
    let months: usize = curves.years.iter().map(|year| year.months.len()).sum();
    assert!(months >= 9);
    for month in curves.years.iter().flat_map(|year| &year.months) {
        let value = with_sign(month.return_pct).replace('-', "−");
        assert!(words.contains(value.trim_end_matches('%')), "{value}");
    }
    assert!(words.contains("The symbols were chosen today"));
    // The others can be put beside it, and it not beside itself.
    assert!(html.contains("backtests?n=1&amp;m=2") && html.contains("backtests?n=1&amp;m=3"));
    assert!(!html.contains("m=1\""));
    assert!(words.contains("open above"));
}

/// The numbers beside each chart.
fn axes(html: &str) -> Vec<String> {
    let all = html.split("<svg class=\"levels\"").skip(1);
    all.map(|one| text(one.split("</svg>").next().unwrap()))
        .collect()
}

#[test]
fn two_tests_have_the_same_scale_and_other_symbols_are_told() {
    let saved = empty("two");
    three(&saved.log);
    let same = page(&saved.log, "n=1&m=2");
    let seen = axes(&same);
    assert_eq!(seen.len(), 4);
    assert_eq!((&seen[0], &seen[1]), (&seen[2], &seen[3]));
    assert!(!text(&same).contains("other symbols"));
    let differ = text(&page(&saved.log, "n=1&m=3"));
    assert!(
        differ.contains("These two were tested on other symbols,"),
        "{differ}"
    );
    assert!(
        differ.contains("quick and other on the same scale."),
        "{differ}"
    );
}

#[test]
fn a_test_without_a_curve_shows_its_numbers_and_the_command() {
    let saved = empty("old");
    let entries = three(&saved.log);
    std::fs::remove_dir_all(saved.log.curves_dir()).unwrap();
    // As an older version wrote it.
    let path = saved.log.path().to_path_buf();
    let list = std::fs::read_to_string(&path).unwrap();
    let old: Vec<String> = (list.lines())
        .map(|line| {
            let mut line: serde_json::Value = serde_json::from_str(line).unwrap();
            let results = line["results"].as_object_mut().unwrap();
            results.remove("drawdown_pct");
            results.remove("pbo");
            line.to_string()
        })
        .collect();
    std::fs::write(&path, old.join("\n") + "\nhalf a line").unwrap();
    let list = page(&saved.log, "");
    assert!(
        lines(&list)
            .iter()
            .all(|row| row[4].contains(NONE) && row[6].contains(NONE))
    );
    assert!(text(&list).contains("1 line that cannot be read"));
    let html = page(&saved.log, "n=1");
    let words = text(&html);
    assert!(!html.contains("class=\"chart\""));
    assert!(
        words.contains("No curve is kept of this backtest."),
        "{words}"
    );
    assert!(words.contains("stockwise backtest ./quick.toml"), "{words}");
    assert!(
        words.contains("It is not known whether it was checked for luck."),
        "{words}"
    );
    assert!(!words.contains("invested on average"), "{words}");
    assert!(words.contains(&entries[0].results.as_ref().unwrap().trades.to_string()));
}

#[test]
fn the_tests_of_a_grid_are_one_line_that_names_no_best_one() {
    let saved = empty("grid");
    let entry = three(&saved.log)[0].clone();
    let grid: Vec<TestEntry> = [-4.0, 31.5, 12.0]
        .into_iter()
        .enumerate()
        .map(|(n, pct)| {
            let mut one = entry.clone();
            one.tested_at = AT + 500;
            one.settings_hash = format!("grid {n}");
            one.results.as_mut().unwrap().return_pct = pct;
            one
        })
        .collect();
    saved.log.add(&grid).unwrap();
    let html = page(&saved.log, "");
    let rows = lines(&html);
    assert_eq!(rows.len(), 4);
    assert!(
        rows[0][0].contains("3 settings tried in one go"),
        "{rows:?}"
    );
    assert!(
        rows[0][1].contains("4.00%") && rows[0][1].contains("31.50%"),
        "{rows:?}"
    );
    assert!(!html.split("</tr>").nth(1).unwrap().contains("href="));
    let words = text(&html);
    assert!(words.contains("of your 3 saved backtests"), "{words}");
    assert!(
        words.contains("leaves out 3 that were tried in a grid"),
        "{words}"
    );
}

#[test]
fn hidden_amounts_leave_nothing_of_the_cash_and_the_number_of_shares() {
    let saved = empty("hidden");
    three(&saved.log);
    for opened in ["n=1", "n=2", "n=1&m=2"] {
        let html = page(&saved.log, opened);
        assert!(html.contains("250000") && html.contains("2,50,000") || html.contains("250,000"));
        let left = when_hidden(&html);
        for amount in ["250000", "2,50,000", "250,000", ">37<", " 37 "] {
            assert!(!left.contains(amount), "{opened}: {amount} in {left}");
        }
        assert!(left.contains("90% of the account") || opened == "n=2");
    }
}

#[test]
fn a_name_from_a_file_cannot_become_part_of_the_page() {
    let saved = empty("names");
    let mut entry = three(&saved.log)[0].clone();
    let evil = "<script>alert(1)</script>";
    entry.strategy = evil.into();
    entry.settings = format!("rules {evil}");
    entry.source = evil.into();
    entry.command = Some(format!("stockwise backtest '{evil}' --cash {evil}"));
    saved.log.add(std::slice::from_ref(&entry)).unwrap();
    for opened in ["", "n=4", "n=1&m=4"] {
        let html = page(&saved.log, opened);
        assert!(!html.contains("<script"), "{opened}");
        assert!(html.contains("&lt;script&gt;"), "{opened}");
    }
}

#[test]
fn an_empty_list_a_list_that_is_off_and_one_that_cannot_be_read_say_so() {
    let saved = empty("none");
    let html = page(&saved.log, "");
    assert!(html.contains("No backtest is saved yet.") && html.contains(EXAMPLE));
    let view = see(&config(), &rows());
    let shelf = read(&saved.log, &mut Numbers::default(), Opened::default()).unwrap();
    let off = backtests(&view, &Ok(shelf), Opened::default(), false);
    assert!(off.contains("test_log = false"));
    let failed = backtests(&view, &Err("<no> access".into()), Opened::default(), true);
    assert!(failed.contains("cannot be read") && failed.contains("&lt;no&gt; access"));
    assert!(contents(&saved.dir).is_empty(), "looking made a file");
}

/// Looking at the tests changes no file, and a new one leaves the numbers of the others.
#[test]
fn numbers_stay_when_a_test_is_added() {
    let saved = empty("numbers");
    three(&saved.log);
    let before = contents(&saved.dir);
    let mut numbers = Numbers::default();
    let opened = Opened::parse("n=2").unwrap();
    let first = read(&saved.log, &mut numbers, opened).unwrap();
    assert_eq!(first.open[0].0.entry.strategy, "slow");
    assert_eq!(contents(&saved.dir), before);
    let tcs = bars("TCS.NS", 300);
    make(
        &saved.log,
        &cross("new", 4, 9, "size = \"90%\""),
        &[tcs],
        None,
        false,
        AT + 900,
    );
    let second = read(&saved.log, &mut numbers, opened).unwrap();
    assert_eq!(second.open[0].0.entry.strategy, "slow");
    assert_eq!(second.tests[0].number, 4);
    assert!(numbers.knows(4) && !numbers.knows(5) && !numbers.knows(0));
    // The list was deleted.
    std::fs::remove_file(saved.log.path()).unwrap();
    let third = read(&saved.log, &mut numbers, opened).unwrap();
    assert!(third.open.is_empty() && numbers.knows(2));
}

#[test]
fn a_fall_is_counted_from_the_best_day_before_it() {
    let day = |d: u32| NaiveDate::from_ymd_opt(2026, 1, d).unwrap();
    let points = vec![
        (day(1), -10.0),
        (day(2), 25.0),
        (day(3), 0.0),
        (day(4), 50.0),
    ];
    let falls: Vec<f64> = below_the_best(&points).iter().map(|p| p.1).collect();
    for (found, want) in falls.iter().zip([-10.0, 0.0, -20.0, 0.0]) {
        assert!((found - want).abs() < 1e-9, "{falls:?}");
    }
}
