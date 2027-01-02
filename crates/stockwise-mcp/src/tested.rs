//! Notes the backtests of an AI app in the log that the command line uses, so that both count together.

use crate::strategy_text::Source;
use std::path::Path;
use stockwise_bus::{Clock, WallClock};
use stockwise_engine::benchmark::Assessment;
use stockwise_engine::calendar::bars_per_year;
use stockwise_engine::{
    ReplayConfig, ReplayResult, TestCommand, TestCurves, TestEntry, TestLog, TestedAs,
    TestedBefore, TomlStrategySpec, tested_before,
};
use stockwise_types::{InstrumentId, MarketEvent, StartingCash};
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
    /// The options that were given. The strategy, symbols and tested days are filled in here.
    pub(crate) options: TestCommand,
    /// What `cpcv` found, for a strategy that was tested alone.
    pub(crate) pbo: Option<f64>,
    /// `qty`, which sets the size of a built-in strategy only.
    pub(crate) qty: Option<&'a str>,
}

/// One of them: its settings, how it was given, and what came of it.
pub(crate) type Test<'a> = (
    &'a TomlStrategySpec,
    &'a Source,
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
    // Also when it is from the settings, which may be others where the command is repeated.
    let cash =
        Some(finished.config.initial_cash.amount).filter(|cash| *cash != StartingCash::DEFAULT);
    let given = finished.options.from.as_deref();
    let (from, to) = asked_for(finished.frame, finished.events, given, &period);
    let entries: Vec<TestEntry> = tests
        .iter()
        .map(|(spec, given, result, assessment)| {
            // A file that has the name of a rule from the chat could be another rule.
            let command = match given {
                Source::Named(given) => {
                    let is_file = Path::new(given).extension().is_some();
                    let qty = finished.qty.filter(|_| !is_file).map(str::to_string);
                    let options = finished.options.clone();
                    let command = TestCommand {
                        strategy: given.clone(),
                        symbols: finished.ids.iter().map(name).collect(),
                        from: from.clone(),
                        to: to.clone(),
                        resolution: finished.frame.name().into(),
                        size: options.size.clone().or(qty),
                        cash: options.cash.or(cash),
                        ..options
                    };
                    Some(command.text())
                }
                Source::Text { .. } => None,
            };
            let tested = TestedAs {
                at: now,
                by: "mcp",
                symbols: finished.ids,
                period: period.clone(),
                resolution: finished.frame.name(),
                source: &source,
                command,
            };
            TestEntry::new(spec, result, assessment, finished.config, tested).with_pbo(finished.pbo)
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
    for (entry, (_, _, result, assessment)) in entries.iter().zip(tests) {
        let notes = assessment.warnings.iter();
        let notes = notes.filter(|w| Some(*w) != assessment.no_trades_reason.as_ref());
        let notes = notes.map(|text| text.replace("AUTO:", "")).collect();
        let curves = TestCurves::new(result, assessment, finished.events, notes);
        // The test counts without them, and the page says that it has none.
        let _ = log.save_curves(entry, &curves);
    }
    Ok(before)
}

/// The days to ask for so that the same bars are tested. `given` is the first day that was asked for.
fn asked_for(
    frame: TimeFrame,
    events: &[MarketEvent],
    given: Option<&str>,
    (from, to): &(String, String),
) -> (Option<String>, String) {
    let opens = || {
        events.iter().filter_map(|event| match event {
            MarketEvent::Bar(bar) => Some((&bar.instrument, bar.open_ts_ns)),
            _ => None,
        })
    };
    let first = opens().min_by_key(|(_, open_ns)| *open_ns);
    let last = opens().max_by_key(|(_, open_ns)| *open_ns);
    let within = given.is_none()
        && first.is_some_and(|(id, open_ns)| frame.is_within_a_session(id, open_ns));
    let to = last
        .and_then(|(id, open_ns)| frame.last_day(id, open_ns))
        .unwrap_or_else(|| to.clone());
    ((!within).then(|| from.clone()), to)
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

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::Decimal;
    use stockwise_types::{Bar, Price};

    #[test]
    fn the_command_asks_for_the_days_that_give_the_same_bars() {
        const MINUTE: i64 = 60 * 1_000_000_000;
        let price = Price::try_new(Decimal::ONE).unwrap();
        // The day is counted from 1970, and the time is in New York's summer.
        let bar = |(day, minute): (i64, i64), minutes: i64| {
            let open_ts_ns = (day * 24 * 60 + 4 * 60 + minute) * MINUTE;
            MarketEvent::Bar(Bar {
                instrument: "AAPL".parse().unwrap(),
                open_ts_ns,
                close_ts_ns: open_ts_ns + minutes * MINUTE - 1,
                open: price,
                high: price,
                low: price,
                close: price,
                volume: Decimal::ONE,
            })
        };
        let of = |frame, bar: MarketEvent, given| {
            asked_for(frame, &[bar], given, &("first".into(), "last".into()))
        };
        let (first, last) = (Some("first".to_string()), "last".to_string());
        // Monday, 30 March 2026 to Thursday. Good Friday is asked for too, or the week would not be over.
        let week = bar((20_542, 570), 3 * 24 * 60 + 390);
        assert_eq!(
            of(TimeFrame::W1, week, None),
            (first.clone(), "2026-04-03".into())
        );
        // A test that began at 12:30 was given no day, unless it was.
        let noon = || bar((20_606, 750), 60);
        assert_eq!(of(TimeFrame::H1, noon(), None), (None, last.clone()));
        assert_eq!(
            of(TimeFrame::H1, noon(), Some("first")),
            (first.clone(), last.clone())
        );
        let open = bar((20_606, 570), 60);
        assert_eq!(of(TimeFrame::H1, open, None), (first, last));
    }
}
