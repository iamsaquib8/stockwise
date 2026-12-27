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
    let saved = SavedTests {
        entries,
        unreadable: 0,
    };
    let shown: Vec<&TestEntry> = saved.entries.iter().rev().collect();
    human(&saved, &shown, all, is_on)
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
    let row = json(&[&entries[0]]);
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
        let row = json(&[&one])["tests"][0]["price_limits"].clone();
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
