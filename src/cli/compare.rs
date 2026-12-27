//! What `stockwise backtest` prints for several strategies tested side by side.

use crate::cli::OutputFormat;
use crate::cli::report::{self, BacktestOutput, Line, Run};
use anyhow::Result;
use serde::Serialize;
use stockwise_engine::benchmark::display_money;
use stockwise_engine::{
    Candidate, Choice, CpcvReport, Highest, TestedBefore, Together, compare_candidates,
};
use stockwise_venues::history::unofficial_text;

/// The report over all strategies. Each check for luck counts all of them.
#[derive(Debug, Serialize)]
pub struct Comparison {
    /// Each strategy as `backtest` reports it alone, on the same bars, cash and costs.
    pub strategies: Vec<BacktestOutput>,
    /// The highest Sharpe ratio. `None` when no strategy traded.
    pub highest_sharpe: Option<Highest>,
    /// With `--walkforward`: what choosing by the train windows came to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub walk_forward_choice: Option<Choice>,
    /// With `--monte-carlo`: how often each strategy came first (percent), in the order of `strategies`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monte_carlo_first_pct: Option<Vec<f64>>,
    /// With `--cpcv`: the settings around every strategy, as one choice.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpcv: Option<CpcvReport>,
    /// How much was tested before on the same symbols. `None` when that is not logged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tested_before: Option<TestedBefore>,
}

impl Comparison {
    /// Compare `strategies`, whose first `cold` periods are left out of the Sharpe ratios because some
    /// were still getting ready.
    pub fn new(strategies: Vec<BacktestOutput>, cold: usize, cpcv: Option<CpcvReport>) -> Self {
        let candidates: Vec<Candidate<'_>> = strategies
            .iter()
            .map(|s| Candidate {
                name: &s.result.strategy,
                returns: s.result.period_returns(),
                walk_forward: s.walk_forward.as_ref(),
            })
            .collect();
        let drawn = strategies[0].monte_carlo.as_ref();
        let Together {
            highest_sharpe,
            walk_forward_choice,
            monte_carlo_first_pct,
        } = compare_candidates(&candidates, cold, drawn.map(|m| (m.iterations, m.seed)));
        Self {
            highest_sharpe,
            walk_forward_choice,
            monte_carlo_first_pct,
            cpcv,
            tested_before: None,
            strategies,
        }
    }
}

/// Print the comparison. `run` holds the settings that all strategies share.
pub fn emit(comparison: &Comparison, run: &Run, format: OutputFormat) -> Result<()> {
    report::note_file(run, format);
    if format != OutputFormat::Human {
        for missing in &comparison.strategies[0].missing_days {
            eprintln!("warning: {}", missing.text());
        }
    }
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(comparison)?),
        OutputFormat::Csv => print!("{}", csv(comparison)),
        OutputFormat::Human => print!("{}", human(comparison, run)),
    }
    Ok(())
}

/// The columns of one backtest, with a row for each strategy, then the settings tried by `--cpcv`.
fn csv(comparison: &Comparison) -> String {
    let count = comparison.strategies.len();
    let mut out = format!("{}\n", report::CSV_HEADER);
    for one in &comparison.strategies {
        let highest = comparison.highest_sharpe.as_ref();
        let is_highest = highest.is_some_and(|h| h.strategy == one.result.strategy);
        let deflated = highest
            .filter(|_| is_highest)
            .and_then(|h| h.deflated_sharpe);
        let before = comparison.tested_before.map(|before| TestedBefore {
            deflated_sharpe: before.deflated_sharpe.filter(|_| is_highest),
            ..before
        });
        out.push_str(&report::csv_row(
            one,
            comparison.cpcv.as_ref(),
            count,
            deflated,
            before.as_ref(),
        ));
        out.push('\n');
    }
    for trial in comparison.cpcv.iter().flat_map(|c| &c.trials) {
        let names = comparison.strategies.iter().map(|s| &s.result.strategy);
        // The settings start with the name of their strategy.
        let own = |name: &&String| {
            let rest = trial.params.strip_prefix(name.as_str());
            rest.is_some_and(|rest| rest.starts_with(": "))
        };
        let strategy = names.clone().find(own).map_or("", String::as_str);
        let symbol = &comparison.strategies[0].symbol;
        out.push_str(&report::trial_csv_row(symbol, strategy, trial));
        out.push('\n');
    }
    out
}

/// `name` in at most `width` characters.
fn fit(name: &str, width: usize) -> String {
    if name.chars().count() <= width {
        return name.to_string();
    }
    name.chars().take(width - 1).chain(['…']).collect()
}

fn human(comparison: &Comparison, run: &Run) -> String {
    let all = &comparison.strategies;
    let first = &all[0];
    let row = report::row;
    let (from, to) = run.period();
    let mut out = format!(
        "Comparing {} strategies on {} ({} bars)\n",
        all.len(),
        report::short(&first.symbol),
        first.bars
    );
    out.push_str(&row("Period", &format!("{from} to {to}")));
    if let Some(file) = &run.args.query.file {
        out.push_str(&row("Symbols", &file.label()));
    }
    out.push_str(&row("Prices", &report::prices_text(first, run)));
    for missing in &first.missing_days {
        out.push_str(&row("Missing", &missing.text()));
    }
    for one in &first.instead {
        out.push_str(&row("Other source", &one.text()));
    }
    for bar in &first.unofficial_closes {
        out.push_str(&row("Last close", &unofficial_text(bar)));
    }
    let cash = first.result.initial_cash;
    let cash = display_money(cash.amount, cash.currency);
    out.push_str(&row(
        "Initial Cash",
        &format!("{cash} {}, for each", run.currency()),
    ));
    out.push_str(&row("Slippage", &report::slippage_text(first, run)));

    out.push_str(&format!(
        "\n  {:<28}{:>10}{:>11}{:>8}{:>8}{:>10}\n",
        "", "RETURN", "DRAWDOWN", "SHARPE", "TRADES", "INVESTED"
    ));
    for one in all {
        let r = &one.result;
        out.push_str(&format!(
            "  {:<28}{:>9.2}%{:>10.2}%{:>8}{:>8}{:>9.0}%\n",
            fit(&r.strategy, 27),
            r.total_return_pct,
            r.max_drawdown_pct,
            r.sharpe.map_or("-".into(), |s| format!("{s:.2}")),
            r.trades,
            one.assessment.exposure.time_in_market_pct,
        ));
    }
    let lines: Vec<Vec<Line<'_>>> = all.iter().map(report::lines).collect();
    // The first line is the strategy. Buy and hold and the index are the same for all.
    for line in &lines[0][1..] {
        out.push_str(&format!(
            "  {:<28}{:>9.2}%{:>10.2}%\n",
            line.name, line.return_pct, line.drawdown_pct
        ));
    }
    out.push('\n');
    out.push_str(&match &comparison.highest_sharpe {
        Some(Highest {
            strategy,
            tries,
            deflated_sharpe,
        }) => {
            let sure = deflated_sharpe.map_or(String::new(), |v| {
                format!(
                    " Deflated Sharpe {v:.2}: the chance that it is better than the luckiest of {tries} \
                     tries without skill. Below 0.95 is no proof."
                )
            });
            row("Highest", &format!("{strategy} has the highest Sharpe ratio.{sure}"))
        }
        None => row("Highest", "none, because no strategy traded."),
    });
    if let Some(text) = (comparison.tested_before.as_ref()).and_then(report::tested_text) {
        out.push_str(&row(
            "Tested before",
            &format!("{text} {}", report::LIST_TESTS),
        ));
    }
    let notes: Vec<Vec<String>> = all.iter().map(notes).collect();
    let shared = |note: &&String| notes.iter().all(|own| own.contains(note));
    for note in notes[0].iter().filter(shared) {
        out.push_str(&row("Note", note));
    }
    for (one, own) in all.iter().zip(&notes) {
        for note in own.iter().filter(|note| !shared(note)) {
            out.push_str(&row("Note", &format!("{}: {note}", one.result.strategy)));
        }
    }
    if let Some(note) = &first.assessment.index_note {
        out.push_str(&row("No index", note));
    }
    let shared = lines[0].iter().skip(1);
    let curves = lines
        .iter()
        .map(|l| &l[0])
        .zip(all)
        .map(|(line, one)| Line {
            name: fit(&one.result.strategy, 13),
            ..*line
        });
    let curves: Vec<Line<'_>> = curves
        .chain(shared.map(|line| Line {
            name: line.name.clone(),
            ..*line
        }))
        .collect();
    out.push_str(&report::sparklines(&curves));
    out.push_str(&checks(comparison));
    out.push_str(&row("Note", report::PAST_RESULTS));
    out
}

/// What the reader has to know about one of the strategies.
fn notes(one: &BacktestOutput) -> Vec<String> {
    let a = &one.assessment;
    let mut out: Vec<String> = a.no_trades_reason.iter().cloned().collect();
    let limit = one.loss_limit.as_ref();
    let reached = limit.filter(|limit| limit.reached_on.is_some());
    out.extend(reached.map(|limit| format!("Loss limit {}", report::loss_limit_text(limit))));
    out.extend(a.warnings.iter().cloned());
    if let Some(top) = a.refused.first().filter(|_| a.no_trades_reason.is_none()) {
        let hint = top.setting.map(report::setting_hint).unwrap_or_default();
        out.push(format!(
            "{} order(s) refused, {} of them because {}. {hint}",
            one.result.rejected_orders, top.count, top.reason
        ));
    }
    out.dedup();
    out
}

/// The checks for luck that were asked for.
fn checks(comparison: &Comparison) -> String {
    let all = &comparison.strategies;
    let mut out = String::new();
    if let Some(choice) = &comparison.walk_forward_choice {
        out.push_str(&format!("  Walk-Forward : {} folds\n", choice.chosen.len()));
        for one in all {
            if let Some(w) = &one.walk_forward {
                out.push_str(&format!(
                    "    {:<28} IS avg {:.2}% | OOS avg {:.2}%\n",
                    fit(&one.result.strategy, 28),
                    w.avg_is_return_pct,
                    w.avg_oos_return_pct
                ));
            }
        }
        out.push_str(&report::row(
            "",
            &format!(
                "Choosing the strategy with the highest Sharpe ratio of each train window gave OOS avg {:.2}%.",
                choice.avg_oos_return_pct
            ),
        ));
    }
    if let Some(first) = &comparison.monte_carlo_first_pct {
        let runs = all[0].monte_carlo.as_ref().map_or(0, |m| m.iterations);
        out.push_str(&format!(
            "  Monte Carlo  : {runs} runs, each with the same bars drawn for all\n"
        ));
        for (one, first) in all.iter().zip(first) {
            if let Some(m) = &one.monte_carlo {
                out.push_str(&format!(
                    "    {:<28} p5 {:.2}% | p50 {:.2}% | p95 {:.2}% | first in {first:.0}%\n",
                    fit(&one.result.strategy, 28),
                    m.return_p5_pct,
                    m.return_p50_pct,
                    m.return_p95_pct,
                ));
            }
        }
    }
    if let Some(cpcv) = &comparison.cpcv {
        out.push_str(&report::cpcv_text(cpcv));
    }
    out
}
