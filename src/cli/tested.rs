//! `stockwise tested`: the finished backtests of this computer. The log itself is [`TestLog`].

use crate::cli::report::{BacktestOutput, Run, short};
use crate::cli::signals::{csv_line, wrapped};
use crate::cli::{OutputFormat, account, last_test, symbols};
use anyhow::{Context, Result};
use chrono::{DateTime, SecondsFormat};
use clap::Args;
use serde_json::{Value, json};
use stockwise_engine::{
    FillModel, FillTiming, NOT_TESTED, ONLY_THIS_LOG, SavedTest, SavedTests, TestCurves, TestEntry,
    TestLog, TestedAs, TestedBefore, TomlStrategySpec, different, price_limit, settings_tried,
    share, tested_before,
};
use stockwise_types::{MarketEvent, StartingCash};
use stockwise_venues::backup::NOT_KEPT;

/// How many tests the text shows without `--all`.
const SHOWN: usize = 20;

/// Which tests to show.
#[derive(Debug, Clone, Args)]
pub struct TestedArgs {
    /// Only tests on these symbols, comma separated. A test on several symbols counts for each.
    #[arg(long, value_delimiter = ',')]
    symbols: Vec<String>,
    /// Only tests of the strategy with this name, whatever its settings were.
    #[arg(long)]
    strategy: Option<String>,
    /// Show every test, not only the newest 20. `--json` and `--csv` always have all.
    #[arg(long)]
    all: bool,
}

/// The log of this computer.
pub(super) fn log() -> TestLog {
    TestLog::beside(&account::shared("paper.db"))
}

/// What the tests of one `backtest` share.
pub(super) struct Ground<'a> {
    pub events: &'a [MarketEvent],
    /// How many periods of the start are left out of the Sharpe ratios.
    pub cold: usize,
    /// Turns a Sharpe ratio of one period into one by the year.
    pub yearly: f64,
    /// Unix time in seconds.
    pub now: i64,
}

/// Note the finished tests `outputs` of `specs` in `log` with their curves, and count the earlier ones. Where `kept`
/// is false, the line has no results and there are no curves. A backtest must not fail because of this, so a problem
/// is a warning.
pub(super) fn note(
    log: &TestLog,
    specs: &[TomlStrategySpec],
    outputs: &[BacktestOutput],
    kept: &[bool],
    run: &Run,
    ground: &Ground<'_>,
) -> Option<TestedBefore> {
    let tests: Vec<TestEntry> = specs
        .iter()
        .zip(outputs)
        .zip(run.args.strategies())
        .zip(kept)
        .map(|(((spec, output), typed), kept)| {
            let tested = TestedAs {
                at: ground.now,
                by: "cli",
                symbols: &run.ids,
                period: run.period(),
                resolution: run.frame.name(),
                source: &output.source,
                command: Some(run.command_for(typed.trim().into())),
            };
            let (result, assessment) = (&output.result, &output.assessment);
            let entry = TestEntry::new(spec, result, assessment, &run.config, tested)
                .with_pbo(output.cpcv.as_ref().map(|c| c.pbo.pbo));
            if *kept {
                entry
            } else {
                entry.without_results()
            }
        })
        .collect();
    let returns: Vec<Vec<f64>> = outputs
        .iter()
        .map(|o| {
            o.result
                .period_returns()
                .get(ground.cold..)
                .unwrap_or_default()
                .to_vec()
        })
        .collect();
    let counted = log
        .read()
        .map(|saved| tested_before(&saved.entries, &tests, &returns, ground.yearly));
    let added = counted.and_then(|before| log.add(&tests).map(|()| before));
    if added.is_ok() && kept.contains(&false) {
        eprintln!("note: `stockwise tested` lists this backtest without its results, {NOT_KEPT}");
    }
    if added.is_ok() {
        let all = tests.iter().zip(outputs).zip(kept);
        for ((entry, output), _) in all.filter(|(_, kept)| **kept) {
            let notes = last_test::notes(output);
            let curves = TestCurves::new(&output.result, &output.assessment, ground.events, notes);
            if let Err(err) = log.save_curves(entry, &curves) {
                let folder = log.curves_dir();
                let folder = folder.display();
                eprintln!(
                    "warning: the dashboard will have no curve of this backtest: {folder}: {err}"
                );
            }
        }
    }
    added
        .map_err(|err| {
            let path = log.path().display();
            eprintln!("warning: later backtests will not count this one: {path}: {err}");
        })
        .ok()
}

/// Execute `stockwise tested`.
pub(super) fn run(args: &TestedArgs, is_on: bool, format: OutputFormat) -> Result<()> {
    let choose = symbols::chooser(format);
    let ids = args
        .symbols
        .iter()
        .map(|typed| Ok(share(&symbols::settle_offline(typed, choose)?.0)));
    let ids: Vec<String> = ids.collect::<Result<_>>()?;
    let log = log();
    let saved = log
        .read()
        .with_context(|| format!("failed to read {}", log.path().display()))?;
    if saved.unreadable > 0 {
        eprintln!(
            "warning: {} line(s) in {} are damaged or from a newer StockWise and left out",
            saved.unreadable,
            log.path().display()
        );
    }
    let name = args.strategy.as_deref().map(str::trim);
    let wanted = |(e, _): &One<'_>| {
        (ids.is_empty() || e.symbols.iter().any(|s| ids.contains(s)))
            && name.is_none_or(|name| e.strategy.trim() == name)
    };
    let tried = settings_tried(&saved.entries);
    let mut shown: Vec<One<'_>> = saved.entries.iter().zip(tried).filter(wanted).collect();
    shown.reverse();
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&json(&shown))?),
        OutputFormat::Csv => print!("{}", csv(&shown)),
        OutputFormat::Human => print!("{}", human(&saved, &shown, &ids, args.all, is_on)),
    }
    Ok(())
}

/// A test, and how many settings were tried on its symbols in an overlapping time, whether or not they are shown.
type One<'a> = (&'a TestEntry, usize);

fn tests_of<'a>(shown: &[One<'a>]) -> Vec<&'a TestEntry> {
    shown.iter().map(|one| one.0).collect()
}

fn human(saved: &SavedTests, shown: &[One<'_>], ids: &[String], all: bool, is_on: bool) -> String {
    let mut out = String::new();
    if !is_on {
        out.push_str(
            "New backtests are not saved: `test_log = false` is in your settings file.\n\n",
        );
    }
    let missing = |id: &&String| !saved.entries.iter().any(|e| e.symbols.contains(id));
    let untested: Vec<String> = ids.iter().filter(missing).map(|id| short(id)).collect();
    if !untested.is_empty() {
        out.push_str(&wrapped(
            "",
            &format!("{}: {NOT_TESTED}.", untested.join(", ")),
        ));
        if untested.len() == ids.len() {
            return out;
        }
        out.push('\n');
    }
    if shown.is_empty() {
        out.push_str(if saved.entries.is_empty() {
            "No backtest is saved yet. This makes and saves the first one:\n\n  \
             stockwise backtest sma-cross --symbols AAPL\n"
        } else {
            "No saved backtest fits.\n"
        });
        return out;
    }
    let count = |n: usize, one: &str| format!("{n} {one}{}", if n == 1 { "" } else { "s" });
    out.push_str(&wrapped(
        "",
        &format!(
            "{}, {}. The more you try, the better the best one looks by luck. {ONLY_THIS_LOG}",
            count(shown.len(), "backtest"),
            count(different(&tests_of(shown)), "different setting"),
        ),
    ));
    let most = if all { shown.len() } else { SHOWN };
    for one in shown.iter().take(most) {
        out.push('\n');
        out.push_str(&block(*one));
    }
    if let Some(left @ 1..) = shown.len().checked_sub(most) {
        out.push_str(&format!("\nNot shown: {left} older. `--all` shows them.\n"));
    }
    out
}

fn block((test, tried): One<'_>) -> String {
    let summary = SavedTest::from_entry(test);
    let made = DateTime::from_timestamp(summary.tested_at, 0).unwrap_or_default();
    let by = if test.by == "mcp" {
        ", by an AI app"
    } else {
        ""
    };
    let symbols = short(&test.symbols.join(", ")).replace(" AUTO:", " ");
    let mut out = wrapped(
        "",
        &format!(
            "{} UTC  {} on {symbols}{by}",
            made.format("%-d %b %Y %H:%M"),
            summary.strategy
        ),
    );
    out.push_str(&wrapped("  Result   : ", &result_text(&summary)));
    if let Some(note) = summary.basket_note() {
        out.push_str(&wrapped("  Basket   : ", &note));
    }
    if let Some(pbo) = summary.pbo {
        let found = format!(
            "in {:.0}% of the checks, the settings that looked best did no better than average",
            pbo * 100.0
        );
        out.push_str(&wrapped("  Luck     : ", &found));
    }
    if tried > 1 {
        let found = format!("one of {tried} settings on these symbols in an overlapping period");
        out.push_str(&wrapped("  Tried    : ", &found));
    }
    out.push_str(&wrapped(
        "  Period   : ",
        &format!("{} to {}, {} bars", test.from, test.to, test.resolution),
    ));
    // The first word is the kind of strategy, which the name mostly says.
    let settings = test.settings.split_once(' ');
    let settings = settings.map_or(test.settings.as_str(), |(_, rest)| rest);
    out.push_str(&wrapped(
        "  Settings : ",
        &format!("{settings}; size {}", test.size),
    ));
    let cash = cash(test).map_or_else(String::new, |cash| format!("; started with {cash}"));
    out.push_str(&wrapped("  Costs    : ", &(costs(test) + &cash)));
    // On one line, so that it can be copied.
    out.push_str(&match &test.command {
        Some(command) => format!("  Again    : {}\n", one_line(command)),
        None => wrapped("  Again    : ", "no command, because the rule was only in a chat with an AI app. Save it as a file to test it here"),
    });
    out
}

fn result_text(summary: &SavedTest) -> String {
    let Some(return_pct) = summary.return_pct else {
        return format!("not saved, {NOT_KEPT}. It counts as a try");
    };
    let hold = summary.hold_pct.map_or(String::new(), |pct| {
        let how = summary
            .vs_holding
            .map_or(String::new(), |v| format!(" ({})", v.label()));
        format!(", buy and hold {pct:.2}%{how}")
    });
    let index = summary.index.as_ref().map_or(String::new(), |idx| {
        format!(", {} {:.2}%", idx.name, idx.return_pct)
    });
    let fall = summary
        .drawdown_pct
        .map_or(String::new(), |pct| format!(", largest fall {pct:.2}%"));
    let sharpe = summary
        .sharpe
        .map_or(String::new(), |ratio| format!(", Sharpe {ratio:.2}"));
    let trades = summary.trades.unwrap_or(0);
    format!("return {return_pct:.2}%{hold}{index}{fall}{sharpe}, {trades} trades closed")
}

/// What orders cost and when they filled.
pub(super) fn costs(test: &TestEntry) -> String {
    let mut text = format!("{} charges, ", test.charges);
    text.push_str(&match test.fill_model {
        FillModel::Fixed => "fixed slippage".to_string(),
        FillModel::SquareRoot { max_volume_pct, .. } => format!(
            "square-root slippage, at most {}% of a bar's volume",
            max_volume_pct.normalize()
        ),
    });
    if price_limits(test) == Some(false) {
        text.push_str(", fills on days locked at a price limit too");
    }
    if test.fill_timing == FillTiming::SameClose {
        text.push_str(", fills at the close of the signal");
    }
    if !test.dividends {
        text.push_str(", without dividends");
    }
    text
}

/// The cash a test started with, when it was not the usual one.
pub(super) fn cash(test: &TestEntry) -> Option<String> {
    let cash = test.initial_cash.parse().ok();
    let cash = cash.filter(|cash| *cash != StartingCash::DEFAULT)?;
    let currency = &test.currency;
    let code = currency.parse();
    let cash = code.map(|code| stockwise_engine::benchmark::display_money(cash, code));
    let cash = cash.unwrap_or_else(|_| test.initial_cash.clone());
    Some(format!("{cash} {currency}"))
}

/// Whether orders did not fill while a share was locked at its price limit. `None` when that means nothing: only
/// shares in India have such limits, and fixed slippage never looks at them.
fn price_limits(test: &TestEntry) -> Option<bool> {
    let FillModel::SquareRoot { price_limits, .. } = test.fill_model else {
        return None;
    };
    let mut ids = test.symbols.iter().filter_map(|s| s.parse().ok());
    ids.any(|id| price_limit::has_limits(&id))
        .then_some(price_limits)
}

/// A strategy file can have any name, and a line break in it would look like another command.
fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// The keys of a test in JSON, which are the columns in CSV.
const KEYS: [&str; 30] = [
    "tested_at",
    "by",
    "strategy",
    "settings",
    "settings_hash",
    "size",
    "symbols",
    "from",
    "to",
    "resolution",
    "source",
    "charges",
    "fill",
    "slippage_model",
    "max_volume_pct",
    "price_limits",
    "dividends_counted",
    "currency",
    "initial_cash",
    "total_return_pct",
    "buy_hold_return_pct",
    "sharpe",
    "trades",
    "command",
    "max_drawdown_pct",
    "pbo",
    "settings_tried",
    "index_symbol",
    "index_return_pct",
    "vs_holding",
];

fn values((test, tried): One<'_>) -> [Value; 30] {
    let summary = SavedTest::from_entry(test);
    let made = DateTime::from_timestamp(test.tested_at, 0).unwrap_or_default();
    [
        json!(made.to_rfc3339_opts(SecondsFormat::Secs, true)),
        json!(test.by),
        json!(test.strategy),
        json!(test.settings),
        json!(test.settings_hash),
        json!(test.size),
        json!(test.symbols),
        json!(test.from),
        json!(test.to),
        json!(test.resolution),
        json!(test.source),
        json!(test.charges),
        json!(test.fill_timing),
        json!(test.fill_model.name()),
        match test.fill_model {
            FillModel::Fixed => Value::Null,
            FillModel::SquareRoot { max_volume_pct, .. } => json!(max_volume_pct.to_string()),
        },
        json!(price_limits(test)),
        json!(test.dividends),
        json!(test.currency),
        json!(test.initial_cash),
        json!(summary.return_pct),
        json!(summary.hold_pct),
        json!(summary.sharpe),
        json!(summary.trades),
        json!(test.command),
        json!(summary.drawdown_pct),
        json!(summary.pbo),
        json!(tried),
        json!(summary.index.as_ref().map(|i| &i.symbol)),
        json!(summary.index.as_ref().map(|i| i.return_pct)),
        json!(summary.vs_holding),
    ]
}

fn json(shown: &[One<'_>]) -> Value {
    let tests = shown.iter().map(|test| {
        let fields = KEYS.map(String::from).into_iter().zip(values(*test));
        fields.collect()
    });
    json!({
        "tests": tests.collect::<Vec<Value>>(),
        "different_settings": different(&tests_of(shown)),
        "note": ONLY_THIS_LOG,
    })
}

fn csv(shown: &[One<'_>]) -> String {
    let lines = shown.iter().map(|test| csv_line(&values(*test)));
    format!("{}\n{}", KEYS.join(","), lines.collect::<String>())
}

#[cfg(test)]
#[path = "tested_tests.rs"]
mod tests;
