//! What the fuzz targets in `fuzz_targets/` call. StockWise is a binary crate
//! with no library, so each parser that reads a user's file lives in a source
//! file that uses nothing else from the crate, and this crate compiles those
//! files directly with `#[path]`. A new `crate::` path in one of them breaks
//! the fuzz build: keep them self-contained.
//!
//! Every function here must return for any input. An `Err` is the right answer
//! to a bad file; a panic, a stack overflow, a hang or a huge allocation is a
//! bug to fix in the parser, with the input as a unit test next to it. The
//! import targets also fail on a row with a number that is not finite.

#[allow(dead_code)]
#[path = "../../src/xlsx.rs"]
mod xlsx;

#[allow(dead_code)]
#[path = "../../src/commands/imports/parse.rs"]
mod imports;

#[path = "../../src/portfolio/trade_date.rs"]
mod trade_date;

#[allow(dead_code)]
#[path = "../../src/backtest/rules/expr.rs"]
mod strategy_expr;

/// A ticker as a portfolio symbol. The app resolves it against its market
/// tables (`RELIANCE` → `RELIANCE.NS`); any string will do here.
fn to_symbol(ticker: &str) -> String {
    ticker.trim().to_uppercase()
}

/// A demat CAS ticker as a portfolio symbol, empty when blank (as in the app).
fn demat_symbol(ticker: &str, exchange: Option<&str>) -> String {
    let t = to_symbol(ticker);
    match exchange {
        Some(x) if !t.is_empty() && x.trim().eq_ignore_ascii_case("BSE") => format!("{t}.BO"),
        _ => t,
    }
}

/// `stockwise import <source> FILE.xlsx`: read every sheet, convert each to
/// CSV, pick one the way the importer does and run the importers on it.
pub fn xlsx_read_all_sheets(bytes: &[u8]) {
    let _ = xlsx::read_first_sheet(bytes);
    let Ok(sheets) = xlsx::read_workbook(bytes) else {
        return;
    };
    for sheet in &sheets {
        let csv = sheet.to_csv();
        check_rows(imports::parse_groww(&csv, &to_symbol));
        check_rows(imports::parse_upstox(&csv, &to_symbol));
        check_rows(imports::parse_cas(&csv, &demat_symbol));
    }
    let _ = xlsx::pick_sheet(&sheets, None, |csv| {
        imports::parse_groww(csv, &to_symbol).is_ok()
    });
    let _ = xlsx::pick_sheet(&sheets, Some("Equity"), |_| false);
}

/// Every number an importer returns is finite: the portfolio file is JSON,
/// which has no infinity or NaN, so one would be saved as `null` and the
/// portfolio would no longer load.
fn check_rows(parsed: anyhow::Result<imports::Parsed>) {
    let Ok(parsed) = parsed else {
        return;
    };
    for row in &parsed.rows {
        assert!(
            row.qty.is_finite()
                && row.avg_cost.is_none_or(f64::is_finite)
                && row
                    .history
                    .iter()
                    .all(|t| t.qty.is_finite() && t.price.is_finite()),
            "non-finite number in {row:?}"
        );
    }
}

/// `stockwise import cas FILE`: casparser's JSON or CSV.
pub fn import_parse_cas(text: &str) {
    check_rows(imports::parse_cas(text, &demat_symbol));
}

/// `stockwise import groww FILE`.
pub fn import_parse_groww(text: &str) {
    check_rows(imports::parse_groww(text, &to_symbol));
}

/// `stockwise import upstox FILE`.
pub fn import_parse_upstox(text: &str) {
    check_rows(imports::parse_upstox(text, &to_symbol));
}

/// The conditions of a strategy file (`backtest -s FILE.toml`). A TOML file
/// has them under `entry` and `exit`; any other input is read as one
/// condition, so the fuzzer can work on the condition language directly.
pub fn strategy_parse(text: &str) {
    let Ok(table) = toml::from_str::<toml::Table>(text) else {
        strategy_condition(text);
        return;
    };
    for key in ["entry", "exit"] {
        match table.get(key) {
            Some(toml::Value::String(cond)) => strategy_condition(cond),
            Some(toml::Value::Array(conds)) => conds
                .iter()
                .filter_map(toml::Value::as_str)
                .for_each(strategy_condition),
            _ => {}
        }
    }
}

fn strategy_condition(cond: &str) {
    if let Ok(ast) = strategy_expr::parse_condition(cond) {
        let mut params = Vec::new();
        ast.params(&mut params);
    }
}

/// A trade date from a broker export or tradebook, day-first and month-first.
pub fn trade_date(text: &str) {
    for month_first in [false, true] {
        if let Some(date) = trade_date::parse_trade_date(text, month_first) {
            let _ = date.to_string();
        }
    }
}
