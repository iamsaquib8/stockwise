//! The latest backtest, kept for the dashboard.

use super::account;
use super::report::{self, BacktestOutput, Run};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::path::{Path, PathBuf};
use stockwise_engine::benchmark::CHOSEN_TODAY;
use stockwise_engine::insights::{Curve, TestFact};
use stockwise_types::private_fs;
use stockwise_venues::backup::NOT_KEPT;

const MAX_POINTS: usize = 200;

pub(super) fn path() -> PathBuf {
    account::shared("last-backtest.json")
}

/// Keep `output` for later. A backtest must not fail because of this, so a problem is a warning. One with
/// prices of Massive, also of a symbol that only its rules look at, is not for keeping: `keep` is false.
pub(super) fn save(path: &Path, output: &BacktestOutput, keep: bool, run: &Run, now: i64) {
    if !keep {
        eprintln!("note: this backtest is not kept for the dashboard, {NOT_KEPT}");
        return;
    }
    let saved = serde_json::to_vec(&fact(output, run, now))
        .map_err(std::io::Error::from)
        .and_then(|body| {
            if let Some(folder) = path.parent() {
                private_fs::create_dir_all(folder)?;
            }
            let new = path.with_extension(format!("{}.tmp", std::process::id()));
            private_fs::write(&new, &body)?;
            std::fs::rename(&new, path)
        });
    if let Err(err) = saved {
        eprintln!("warning: the dashboard will not show this backtest: {err}");
    }
}

/// `None` when nothing was saved or it cannot be read.
pub(super) fn read(path: &Path) -> Option<TestFact> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn fact(output: &BacktestOutput, run: &Run, now: i64) -> TestFact {
    let result = &output.result;
    let assessment = &output.assessment;
    let lines = report::lines(output);
    let (from, to) = run.period();
    let start = result.initial_cash.amount;
    let hold = lines.iter().find(|l| l.name == report::BUY_AND_HOLD);
    let index = assessment.index.as_ref();
    let symbols = run.symbols();
    let mut again = run.clone();
    again.args.cpcv = true;
    let mut larger = again.clone();
    larger.args.size = Some("25%".into());
    TestFact {
        strategy: result.strategy.clone(),
        from,
        to,
        tested_at: now,
        return_pct: result.total_return_pct,
        hold_pct: hold.map(|l| l.return_pct),
        index: index.map(|i| {
            let name = stockwise_engine::benchmark::index_name(&i.symbol);
            (name.to_string(), i.total_return_pct)
        }),
        invested_pct: Some(assessment.exposure.avg_cash_used_pct),
        // With several symbols the engine still counts falls between two prices of one day.
        falls_pct: hold
            .filter(|_| symbols.len() == 1)
            .map(|l| (result.max_drawdown_pct, l.drawdown_pct)),
        pbo: output.cpcv.as_ref().map(|c| c.pbo.pbo),
        no_trades: assessment.no_trades_reason.as_deref().map(plain),
        note: note(output),
        command: again.command(),
        larger: larger.command(),
        curves: lines
            .iter()
            .map(|line| Curve {
                name: line.name.clone(),
                points: thin(line.curve, start),
            })
            .collect(),
        symbols,
    }
}

/// What the numbers do not show, for the page's few lines.
fn note(output: &BacktestOutput) -> Option<String> {
    let missing = output.missing_days.iter();
    let why = output.assessment.no_trades_reason.as_ref();
    let warnings = output.assessment.warnings.iter();
    let warnings = warnings.filter(|w| Some(*w) != why);
    let notes: Vec<String> = [
        report::not_bought_note(output),
        first_of(missing.map(|m| format!("This test has {}.", m.text()))),
        first_of(list_note_last(warnings).map(|w| format!("Warning: {}.", plain(w)))),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!notes.is_empty()).then(|| notes.join(" "))
}

/// All that the numbers of `output` do not show, for the curves that are kept of it.
pub(super) fn notes(output: &BacktestOutput) -> Vec<String> {
    let why = output.assessment.no_trades_reason.as_ref();
    let warnings = output.assessment.warnings.iter();
    let warnings = list_note_last(warnings.filter(|w| Some(*w) != why));
    let missing = output.missing_days.iter();
    let missing = missing.map(|m| format!("This test has {}.", m.text()));
    let first = report::not_bought_note(output).into_iter().chain(missing);
    first.chain(warnings.map(|w| plain(w))).collect()
}

/// `warnings` with the note that every list of symbols gets at the end: only the first is shown.
fn list_note_last<'a>(
    warnings: impl Iterator<Item = &'a String> + Clone,
) -> impl Iterator<Item = &'a String> {
    let own = warnings.clone().filter(|w| *w != CHOSEN_TODAY);
    own.chain(warnings.filter(|w| *w == CHOSEN_TODAY))
}

/// Engine texts name symbols in full.
pub(super) fn plain(text: &str) -> String {
    text.replace("AUTO:", "")
}

/// The first of `texts`, and how many others the backtest itself lists.
fn first_of(mut texts: impl Iterator<Item = String>) -> Option<String> {
    let first = texts.next()?;
    Some(match texts.count() {
        0 => first,
        more => format!("{first} The backtest lists {more} more like this."),
    })
}

/// At most [`MAX_POINTS`] points, always with the last one.
fn thin(curve: &[(i64, Decimal)], start: Decimal) -> Vec<(i64, f64)> {
    let step = curve.len().div_ceil(MAX_POINTS - 1).max(1);
    let last = curve.len().saturating_sub(1);
    curve
        .iter()
        .enumerate()
        .filter(|(i, _)| i % step == 0 || *i == last)
        .filter_map(|(_, (ts_ns, value))| {
            let pct = (value.checked_div(start)? - Decimal::ONE) * Decimal::ONE_HUNDRED;
            Some((ts_ns / 1_000_000_000, pct.to_f64()?))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    #[test]
    fn a_long_curve_is_thinned_but_keeps_its_ends() {
        for len in [1_usize, 2, 199, 200, 201, 1_253, 5_000] {
            let curve: Vec<_> = (0..len)
                .map(|i| (i as i64 * 1_000_000_000, dec!(100) + Decimal::from(i)))
                .collect();
            let thinned = thin(&curve, dec!(100));
            assert!(thinned.len() <= MAX_POINTS, "{len}: {}", thinned.len());
            assert_eq!(thinned.first(), Some(&(0, 0.0)));
            assert_eq!(thinned.last().map(|p| p.0), Some(len as i64 - 1));
        }
        assert!(thin(&[], dec!(100)).is_empty());
        assert!(thin(&[(0, dec!(1))], dec!(0)).is_empty());
    }

    #[test]
    fn what_is_wrong_with_the_test_comes_before_the_note_on_every_list() {
        let texts = |warnings: &[&str]| {
            let warnings: Vec<String> = warnings.iter().map(ToString::to_string).collect();
            first_of(list_note_last(warnings.iter()).map(Clone::clone))
        };
        let more = "a cold start The backtest lists 1 more like this.";
        assert_eq!(
            texts(&[CHOSEN_TODAY, "a cold start"]).as_deref(),
            Some(more)
        );
        assert_eq!(texts(&[CHOSEN_TODAY]).as_deref(), Some(CHOSEN_TODAY));
        assert_eq!(texts(&[]), None);
    }

    #[test]
    fn a_missing_or_damaged_file_is_no_test() {
        let path = std::env::temp_dir().join(format!("sw-last-{}.json", std::process::id()));
        assert_eq!(read(&path), None);
        std::fs::write(&path, "{\"strategy\":").unwrap();
        assert_eq!(read(&path), None);
        let _ = std::fs::remove_file(&path);
    }
}
