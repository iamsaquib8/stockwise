use super::*;

fn test(command: &str) -> TestEntry {
    let line = json!({
        "format": 1, "tested_at": 1_798_000_000, "by": "mcp", "strategy": "quick",
        "settings": "sma_cross fast=5 slow=20", "settings_hash": "abc", "size": "25% of the account",
        "symbols": ["AUTO:AAPL", "AUTO:MSFT"], "from": "2024-01-02", "to": "2024-12-31",
        "resolution": "1d", "source": "yahoo", "charges": "us-zero", "fill_timing": "next-open",
        "fill_model": {"name": "square-root", "max_volume_pct": "10"}, "dividends": false,
        "currency": "USD", "initial_cash": "5000", "command": command, "version": "0.9.0",
        "results": {"return_pct": 12.345, "hold_pct": null, "sharpe": null, "trades": 3}
    });
    serde_json::from_value(line).unwrap()
}

fn text(entries: Vec<TestEntry>, all: bool, is_on: bool) -> String {
    text_for(entries, &[], all, is_on)
}

fn text_for(entries: Vec<TestEntry>, ids: &[String], all: bool, is_on: bool) -> String {
    let saved = SavedTests {
        entries,
        unreadable: 0,
    };
    let tried = settings_tried(&saved.entries);
    let mut shown: Vec<One<'_>> = saved.entries.iter().zip(tried).collect();
    shown.reverse();
    human(&saved, &shown, ids, all, is_on)
}

#[test]
fn a_test_is_readable_and_fits_the_terminal() {
    let shown = text(vec![test("stockwise backtest x\n--force")], false, true);
    for words in [
        "1 backtest, 1 different setting.",
        "quick on AAPL, MSFT, by an AI app",
        "return 12.35%, 3 trades closed",
        "2024-01-02 to 2024-12-31, 1d bars",
        "fast=5 slow=20; size 25% of the account",
        "without dividends; started with 5,000.00 USD",
        "Again    : stockwise backtest x --force\n",
    ] {
        let flat = shown.split_whitespace().collect::<Vec<_>>().join(" ");
        let words = words.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(flat.contains(&words), "{words} is not in\n{shown}");
    }
    assert!(shown.lines().all(|l| l.chars().count() <= 90), "{shown}");
}

#[test]
fn only_the_newest_are_shown_unless_all_are_asked_for() {
    let many = || {
        (0..SHOWN + 2)
            .map(|n| test(&format!("n{n}")))
            .collect::<Vec<_>>()
    };
    let some = text(many(), false, true);
    assert!(
        some.contains("22 backtests, 1 different setting."),
        "{some}"
    );
    assert!(
        some.contains(": n21\n") && some.contains(": n2\n"),
        "{some}"
    );
    assert!(!some.contains(": n1\n"), "{some}");
    assert!(some.find(": n21\n") < some.find(": n20\n"), "{some}");
    assert!(some.contains("Not shown: 2 older."), "{some}");
    let all = text(many(), true, true);
    assert!(
        all.contains(": n0\n") && !all.contains("Not shown"),
        "{all}"
    );
}

#[test]
fn an_empty_log_says_how_to_begin_and_a_log_that_is_off_says_so() {
    let first = text(Vec::new(), false, true);
    assert!(first.contains("stockwise backtest sma-cross"), "{first}");
    assert!(text(Vec::new(), false, false).contains("`test_log = false`"));
}

#[test]
fn a_test_without_results_is_listed_and_shows_none() {
    let kept_back = || vec![test("again").without_results()];
    let shown = text(kept_back(), false, true);
    assert!(
        shown.contains("Result   : not saved, because it has prices of Massive"),
        "{shown}"
    );
    assert!(
        shown.contains("1 backtest, 1 different setting."),
        "{shown}"
    );
    let entries = kept_back();
    let row = json(&[(&entries[0], 1)]);
    for key in [
        "total_return_pct",
        "buy_hold_return_pct",
        "sharpe",
        "trades",
    ] {
        assert!(row["tests"][0][key].is_null(), "{key}: {row}");
    }
}

#[test]
fn a_test_says_whether_orders_filled_at_a_price_limit() {
    let with = |symbol: &str, model: FillModel| {
        let mut one = test("x");
        one.symbols = vec![symbol.into()];
        one.fill_model = model;
        let row = json(&[(&one, 1)])["tests"][0]["price_limits"].clone();
        let shown = text(vec![one], false, true);
        (row, shown.split_whitespace().collect::<Vec<_>>().join(" "))
    };
    let (on, off) = (
        FillModel::default(),
        FillModel::default().with_price_limits(false),
    );
    let told = "fills on days locked at a price limit too";
    for (symbol, model, row, is_told) in [
        ("AUTO:TINY.NS", on, json!(true), false),
        ("AUTO:TINY.NS", off, json!(false), true),
        // Without such limits there is nothing to say.
        ("AUTO:AAPL", off, Value::Null, false),
        ("AUTO:TINY.NS", FillModel::Fixed, Value::Null, false),
    ] {
        let (found, shown) = with(symbol, model);
        assert_eq!(found, row, "{symbol} {model:?}");
        assert_eq!(shown.contains(told), is_told, "{symbol} {model:?}: {shown}");
    }
}

#[test]
fn what_was_found_about_falls_and_luck_is_listed_when_it_is_known() {
    // A line of an older version has neither.
    let old = text(vec![test("x")], false, true);
    assert!(!old.contains("fall") && !old.contains("Luck"), "{old}");
    assert!(!old.contains("Tried"), "{old}");
    let mut new = test("y");
    new.settings_hash = "other".into();
    let results = new.results.as_mut().unwrap();
    (results.drawdown_pct, results.pbo) = (Some(8.765), Some(0.57));
    let entries = [test("x"), new];
    let tried = settings_tried(&entries);
    assert_eq!(tried, [2, 2]);
    let shown = block((&entries[1], tried[1]));
    let flat = shown.split_whitespace().collect::<Vec<_>>().join(" ");
    for words in [
        "return 12.35%, largest fall 8.77%, 3 trades closed",
        "Luck : in 57% of the checks",
        "Tried : one of 2 settings on these symbols",
    ] {
        assert!(flat.contains(words), "{words} is not in\n{shown}");
    }
    let rows = json(&[(&entries[0], 2), (&entries[1], 2)]);
    assert!(rows["tests"][0]["max_drawdown_pct"].is_null());
    assert_eq!(rows["tests"][1]["max_drawdown_pct"], 8.765);
    assert_eq!(rows["tests"][1]["pbo"], 0.57);
    assert_eq!(rows["tests"][1]["settings_tried"], 2);
}

#[test]
fn index_holding_verdict_basket_and_not_tested_are_shown() {
    let mut lost = test("x");
    lost.symbols = vec!["AUTO:AAPL".into(), "AUTO:MSFT".into()];
    let results = lost.results.as_mut().unwrap();
    results.return_pct = 4.0;
    results.hold_pct = Some(10.0);
    results.index = Some("^SP500TR".into());
    results.index_pct = Some(8.5);
    let shown = text(vec![lost.clone()], false, true);
    let flat = shown.split_whitespace().collect::<Vec<_>>().join(" ");
    for words in [
        "buy and hold 10.00% (lost to holding)",
        "S&P 500 with dividends 8.50%",
        "Basket : one of a basket of 2",
    ] {
        assert!(flat.contains(words), "{words} is not in\n{shown}");
    }
    let rows = json(&[(&lost, 1)]);
    assert_eq!(rows["tests"][0]["index_symbol"], "^SP500TR");
    assert_eq!(rows["tests"][0]["index_return_pct"], 8.5);
    assert_eq!(rows["tests"][0]["vs_holding"], "lost");

    let missing = text_for(Vec::new(), &["AUTO:NVDA".into()], false, true);
    assert_eq!(missing, "NVDA: not tested.\n");
}

#[test]
fn only_a_share_without_any_saved_test_is_not_tested() {
    let ids = ["AUTO:AAPL".to_string(), "AUTO:NVDA".to_string()];
    let mut made = test("x");
    made.symbols = vec!["AUTO:AAPL".into()];

    // Only another strategy was tested on AAPL.
    let saved = SavedTests {
        entries: vec![made.clone()],
        unreadable: 0,
    };
    let shown = human(&saved, &[], &ids[..1], false, true);
    assert_eq!(shown, "No saved backtest fits.\n");
    let shown = human(&saved, &[], &ids, false, true);
    assert_eq!(shown, "NVDA: not tested.\n\nNo saved backtest fits.\n");

    // The list of AAPL does not hide that NVDA has none.
    let shown = text_for(vec![made], &ids, false, true);
    assert!(shown.starts_with("NVDA: not tested.\n\n"), "{shown}");
    assert!(!shown.contains("AAPL: not tested"), "{shown}");
}
