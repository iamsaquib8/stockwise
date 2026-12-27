//! Notes the backtests of an AI app in the log that the command line uses, so that both count together.

use std::path::Path;
use stockwise_bus::{Clock, WallClock};
use stockwise_engine::benchmark::Assessment;
use stockwise_engine::calendar::bars_per_year;
use stockwise_engine::{
    ReplayConfig, ReplayResult, TestCommand, TestEntry, TestLog, TestedAs, TestedBefore,
    TomlStrategySpec, tested_before,
};
use stockwise_types::{InstrumentId, MarketEvent};
use stockwise_venues::references::name;
use stockwise_venues::{TimeFrame, history, route_venue};

/// What the tests of one `run_backtest` share.
pub(crate) struct Finished<'a> {
    pub(crate) ids: &'a [InstrumentId],
    pub(crate) frame: TimeFrame,
    pub(crate) events: &'a [MarketEvent],
    pub(crate) config: &'a ReplayConfig,
    /// How many periods of the start are left out of the Sharpe ratios.
    pub(crate) cold: usize,
    /// The options that were given. The strategy, symbols and dates are filled in here.
    pub(crate) options: TestCommand,
    /// `qty`, which sets the size of a built-in strategy only.
    pub(crate) qty: Option<&'a str>,
}

/// One of them: its settings, what it was called, and what came of it.
pub(crate) type Test<'a> = (
    &'a TomlStrategySpec,
    &'a str,
    &'a ReplayResult,
    &'a Assessment,
);

/// Add `tests` to `log` and count the earlier ones.
pub(crate) fn note(
    log: &TestLog,
    finished: &Finished<'_>,
    tests: &[Test<'_>],
) -> std::io::Result<TestedBefore> {
    let now = WallClock::new().now_ns() / 1_000_000_000;
    let period = period(finished);
    let source = source(finished.ids);
    let entries: Vec<TestEntry> = tests
        .iter()
        .map(|(spec, given, result, assessment)| {
            let is_file = Path::new(given).extension().is_some();
            let qty = finished.qty.filter(|_| !is_file).map(str::to_string);
            let options = finished.options.clone();
            let command = TestCommand {
                strategy: (*given).to_string(),
                symbols: finished.ids.iter().map(name).collect(),
                from: period.0.clone(),
                to: period.1.clone(),
                resolution: finished.frame.name().into(),
                size: options.size.clone().or(qty),
                ..options
            };
            let tested = TestedAs {
                at: now,
                by: "mcp",
                symbols: finished.ids,
                period: period.clone(),
                resolution: finished.frame.name(),
                source: &source,
                command: command.text(),
            };
            TestEntry::new(spec, result, assessment, finished.config, tested)
        })
        .collect();
    let returns: Vec<Vec<f64>> = tests
        .iter()
        .map(|(_, _, result, _)| {
            let returns = result.period_returns();
            returns.get(finished.cold..).unwrap_or_default().to_vec()
        })
        .collect();
    let yearly = bars_per_year(finished.events).sqrt();
    let before = tested_before(&log.read()?.entries, &entries, &returns, yearly);
    log.add(&entries)?;
    Ok(before)
}

/// First and last day tested, as the command line names them.
fn period(finished: &Finished<'_>) -> (String, String) {
    let bars = || {
        finished.events.iter().filter_map(|event| match event {
            MarketEvent::Bar(bar) => Some(bar),
            _ => None,
        })
    };
    let last = match finished.frame {
        // The day that ends the week.
        TimeFrame::W1 => bars().map(|bar| bar.close_ts_ns).max(),
        _ => bars().map(|bar| bar.open_ts_ns).max(),
    };
    let day = |ns: Option<i64>| match (finished.ids.first(), ns) {
        (Some(id), Some(ns)) => history::session_date(id, ns),
        _ => String::new(),
    };
    (day(bars().map(|bar| bar.open_ts_ns).min()), day(last))
}

fn source(ids: &[InstrumentId]) -> String {
    let mut names: Vec<&str> = Vec::new();
    for venue in ids.iter().map(route_venue) {
        if !names.contains(&venue) {
            names.push(venue);
        }
    }
    names.join(",")
}
