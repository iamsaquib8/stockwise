//! Formatting, HTML heatmap report, and `tested` log integration for `backtest --grid`.

use crate::cli::report::{GENERATOR, Run};
use crate::cli::report_html::esc;
use crate::cli::{OutputFormat, csv_escape, tested};
use anyhow::{Context, Result};
use serde::Serialize;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use stockwise_engine::benchmark::Assessment;
use stockwise_engine::{
    DEFAULT_MAX_GRID_COMBINATIONS, GridReport, GridTrial, ReplayResult, TestEntry, TestLog,
    TestedAs, TestedBefore, TomlStrategySpec, tested_before,
};
use stockwise_types::private_fs;
use stockwise_venues::backup::NOT_KEPT;

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Maximum rows printed in the human terminal summary table.
const MAX_HUMAN_ROWS: usize = 20;

/// Combined grid search report emitted by `stockwise backtest --grid`.
#[derive(Debug, Clone, Serialize)]
pub struct GridOutput {
    /// Strategy name (from the base strategy spec).
    pub strategy: String,
    /// Comma-separated canonical symbols tested.
    pub symbol: String,
    /// Price data source name.
    pub source: String,
    /// Date/timestamp of the newest tested bar.
    pub last_bar: String,
    /// Full grid evaluation report (trials, PBO, DSR, best raw vs best luck-adjusted).
    #[serde(flatten)]
    pub report: GridReport,
    /// Earlier tests in `stockwise tested` on the same symbols and overlapping dates.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tested_before: Option<TestedBefore>,
    /// Any warnings collected during loading/replay.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Metadata needed when recording grid trials in `TestLog`.
pub(super) struct GridLogMeta<'a> {
    pub kept: bool,
    pub assessment: &'a Assessment,
    pub source: &'a str,
    pub cold: usize,
    pub yearly: f64,
    pub now: i64,
}

/// Record every evaluated grid combination in `TestLog` (`stockwise tested`) and count earlier tries.
pub(super) fn note_grid(
    log: &TestLog,
    runs: &[(TomlStrategySpec, ReplayResult)],
    run: &Run,
    meta: GridLogMeta<'_>,
) -> Option<TestedBefore> {
    let base_cmd = run.command_for(run.args.strategy.trim().into());
    let entries: Vec<TestEntry> = runs
        .iter()
        .map(|(spec, result)| {
            let tested = TestedAs {
                at: meta.now,
                by: "cli",
                symbols: &run.ids,
                period: run.period(),
                resolution: run.frame.name(),
                source: meta.source,
                command: Some(base_cmd.clone()),
            };
            let entry = TestEntry::new(spec, result, meta.assessment, &run.config, tested);
            if meta.kept {
                entry
            } else {
                entry.without_results()
            }
        })
        .collect();
    let returns: Vec<Vec<f64>> = runs
        .iter()
        .map(|(_, res)| {
            res.period_returns()
                .get(meta.cold..)
                .unwrap_or_default()
                .to_vec()
        })
        .collect();
    let counted = log
        .read()
        .map(|saved| tested_before(&saved.entries, &entries, &returns, meta.yearly));
    let added = counted.and_then(|before| log.add(&entries).map(|()| before));
    if added.is_ok() && !meta.kept {
        eprintln!("note: `stockwise tested` lists these grid trials without results, {NOT_KEPT}");
    }
    added
        .map_err(|err| {
            let path = log.path().display();
            eprintln!("warning: later backtests will not count these grid trials: {path}: {err}");
        })
        .ok()
}

/// Log grid trials to the default computer log when enabled.
pub(super) fn note_default(
    enabled: bool,
    runs: &[(TomlStrategySpec, ReplayResult)],
    run: &Run,
    meta: GridLogMeta<'_>,
) -> Option<TestedBefore> {
    enabled
        .then(|| note_grid(&tested::log(), runs, run, meta))
        .flatten()
}

/// Emit the grid report in the chosen format and optionally write `--report <file.html>`.
pub(super) fn emit(
    output: &GridOutput,
    run: &Run,
    format: OutputFormat,
    report_path: Option<&Path>,
) -> Result<()> {
    if let Some(path) = report_path {
        let page = html(output, run);
        private_fs::write(path, page.as_bytes())
            .with_context(|| format!("failed to write HTML report to {}", path.display()))?;
        if format == OutputFormat::Human {
            eprintln!("saved grid report to {}", path.display());
        }
    }
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(output)?),
        OutputFormat::Csv => print!("{}", csv(output)),
        OutputFormat::Human => print!("{}", human(output, run)),
    }
    Ok(())
}

/// Render human-readable grid search summary with side-by-side raw vs luck-adjusted comparison.
#[must_use]
pub fn human(output: &GridOutput, run: &Run) -> String {
    let r = &output.report;
    let mut out = String::new();
    let (from, to) = run.period();
    let _ = writeln!(out, "Parameter Grid Search: {}", output.strategy);
    let _ = writeln!(
        out,
        "Symbols: {}  |  Period: {from}..{to} ({})  |  Bars: {}",
        output.symbol,
        run.frame.name(),
        r.periods
    );
    let _ = writeln!(
        out,
        "Grid: {}  |  Evaluated: {} of {} ({} skipped invalid)  |  Cap: {DEFAULT_MAX_GRID_COMBINATIONS}",
        r.grid.to_cli_string(),
        r.evaluated,
        r.cartesian_size,
        r.skipped_invalid
    );
    if let Some(before) = &output.tested_before {
        let _ = writeln!(
            out,
            "Honesty log: {} earlier settings + {} grid tries = {} total tries counted",
            before.settings, r.evaluated, before.tries
        );
    }
    if let Some(pbo) = &r.pbo {
        let _ = writeln!(
            out,
            "CPCV / PBO: {:.1}% across {} splits ({} groups, purge={}, embargo={})  |  Median OOS Sharpe: {:.2}",
            pbo.pbo * 100.0,
            pbo.n_splits,
            pbo.n_groups,
            r.purge,
            r.embargo,
            pbo.median_oos_sharpe
        );
    }
    if let Some(threshold) = r.max_pbo {
        let status = if r.rejected {
            "REJECTED"
        } else if r.pbo.is_none() {
            "SKIPPED (not evaluated)"
        } else {
            "PASS"
        };
        let _ = writeln!(
            out,
            "Max PBO gate ({:.1}%): {status}{}",
            threshold * 100.0,
            r.rejection_reason
                .as_deref()
                .map(|msg| format!(" — {msg}"))
                .unwrap_or_default()
        );
    }
    for note in &r.notes {
        let _ = writeln!(out, "Note: {note}");
    }
    for w in &output.warnings {
        let _ = writeln!(out, "Warning: {w}");
    }

    let raw = &r.trials[r.best_raw_index];
    let adj = &r.trials[r.best_luck_adjusted_index];
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Best raw in-sample vs Best luck-adjusted / lowest-PBO:"
    );
    let _ = writeln!(
        out,
        "  Raw in-sample   : {:<28} return {:>7.2}%  Sharpe {:>5.2}  DSR {:>5}  OOS {:>5}  PBO {:>6}",
        raw.params,
        raw.total_return_pct,
        raw.sharpe,
        fmt_opt(raw.dsr),
        fmt_opt(raw.oos_sharpe),
        fmt_pct(raw.trial_pbo),
    );
    let _ = writeln!(
        out,
        "  Luck-adjusted   : {:<28} return {:>7.2}%  Sharpe {:>5.2}  DSR {:>5}  OOS {:>5}  PBO {:>6}",
        adj.params,
        adj.total_return_pct,
        adj.sharpe,
        fmt_opt(adj.dsr),
        fmt_opt(adj.oos_sharpe),
        fmt_pct(adj.trial_pbo),
    );
    if raw.index != adj.index {
        let _ = writeln!(
            out,
            "  Warning: raw winner differs from luck-adjusted winner — strong sign of in-sample overfitting."
        );
    }

    let mut ranked: Vec<&GridTrial> = r.trials.iter().collect();
    ranked.sort_by(|a, b| {
        b.luck_adjusted_score
            .total_cmp(&a.luck_adjusted_score)
            .then_with(|| a.index.cmp(&b.index))
    });

    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "{:<28} {:>8} {:>7} {:>7} {:>6} {:>7} {:>7} {:>7} {:>6}",
        "Params", "Return%", "MaxDD%", "Sharpe", "DSR", "IS_SR", "OOS_SR", "PBO%", "Flag"
    );
    let _ = writeln!(out, "{}", "-".repeat(94));
    for t in ranked.iter().take(MAX_HUMAN_ROWS) {
        let flag = if t.pbo_flagged { "REJECT" } else { "ok" };
        let _ = writeln!(
            out,
            "{:<28} {:>8.2} {:>7.2} {:>7.2} {:>6} {:>7} {:>7} {:>7} {:>6}",
            truncate(&t.params, 28),
            t.total_return_pct,
            t.max_drawdown_pct,
            t.sharpe,
            fmt_opt(t.dsr),
            fmt_opt(t.is_sharpe),
            fmt_opt(t.oos_sharpe),
            fmt_pct(t.trial_pbo),
            flag,
        );
    }
    if ranked.len() > MAX_HUMAN_ROWS {
        let _ = writeln!(
            out,
            "... and {} more combinations (use --json, --csv, or --report for all).",
            ranked.len() - MAX_HUMAN_ROWS
        );
    }
    out
}

/// CSV header for grid search output.
pub const CSV_HEADER: &str = "params,total_return_pct,max_drawdown_pct,sharpe,dsr,is_sharpe,oos_sharpe,oos_degradation_pct,trial_pbo,wf_oos_avg_pct,luck_adjusted_score,trades,win_rate,final_equity,total_fees,pbo_flagged,grid_pbo,rejected_reason";

/// Render CSV with one row per evaluated parameter combination.
#[must_use]
pub fn csv(output: &GridOutput) -> String {
    let r = &output.report;
    let grid_pbo = r
        .pbo
        .as_ref()
        .map(|p| format!("{:.6}", p.pbo))
        .unwrap_or_default();
    let mut out = String::new();
    let _ = writeln!(out, "{CSV_HEADER}");
    for t in &r.trials {
        let _ = writeln!(
            out,
            "{},{:.6},{:.6},{:.6},{},{},{},{},{},{},{:.6},{},{:.6},{},{},{},{},{}",
            csv_escape(&t.params),
            t.total_return_pct,
            t.max_drawdown_pct,
            t.sharpe,
            fmt_opt_csv(t.dsr),
            fmt_opt_csv(t.is_sharpe),
            fmt_opt_csv(t.oos_sharpe),
            fmt_opt_csv(t.oos_degradation_pct),
            fmt_opt_csv(t.trial_pbo),
            fmt_opt_csv(t.wf_oos_avg_pct),
            t.luck_adjusted_score,
            t.trades,
            t.win_rate,
            csv_escape(&t.final_equity),
            csv_escape(&t.total_fees),
            t.pbo_flagged,
            grid_pbo,
            csv_escape(t.rejected_reason.as_deref().unwrap_or("")),
        );
    }
    out
}

/// Render a 100% self-contained offline HTML report with side-by-side comparison,
/// parameter heatmap (for 2D grids), and ranked table. Zero scripts, zero network requests.
#[must_use]
pub fn html(output: &GridOutput, run: &Run) -> String {
    let r = &output.report;
    let (from, to) = run.period();
    let raw = &r.trials[r.best_raw_index];
    let adj = &r.trials[r.best_luck_adjusted_index];
    let grid_pbo_text = r
        .pbo
        .as_ref()
        .map_or("n/a".into(), |p| format!("{:.1}%", p.pbo * 100.0));
    let med_oos_text = r
        .pbo
        .as_ref()
        .map_or("n/a".into(), |p| format!("{:.2}", p.median_oos_sharpe));
    let (status_text, status_class) = if r.rejected {
        ("REJECTED", "bad")
    } else if r.max_pbo.is_none() {
        ("n/a", "soft")
    } else if r.pbo.is_none() {
        ("SKIPPED", "soft")
    } else {
        ("PASS", "good")
    };

    let mut page = String::new();
    let _ = writeln!(
        page,
        "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         {GENERATOR} {VERSION}\">\
         <title>Grid Search: {} on {}</title><style>{GRID_STYLE}</style></head><body><main>",
        esc(&output.strategy),
        esc(&output.symbol)
    );
    let _ = writeln!(
        page,
        "<h1>Grid Search: {}</h1>\
         <p class=\"soft\">{} &middot; {from} to {to} ({}) &middot; {} &middot; grid <code>{}</code></p>",
        esc(&output.strategy),
        esc(&output.symbol),
        esc(run.frame.name()),
        esc(&output.source),
        esc(&r.grid.to_cli_string())
    );

    if r.rejected {
        let _ = writeln!(
            page,
            "<section class=\"banner bad\"><b>Overfitting gate rejected this grid:</b> {}</section>",
            esc(r
                .rejection_reason
                .as_deref()
                .unwrap_or("PBO exceeded threshold"))
        );
    }

    let _ = writeln!(
        page,
        "<div class=\"tiles\">\
         <div class=\"tile\"><b>{}</b><span>Evaluated ({} skipped)</span></div>\
         <div class=\"tile\"><b>{}</b><span>Grid PBO</span></div>\
         <div class=\"tile\"><b>{}</b><span>Median OOS Sharpe</span></div>\
         <div class=\"tile\"><b>{}</b><span>Best raw DSR</span></div>\
         <div class=\"tile\"><b class=\"{status_class}\">{status_text}</b><span>Max PBO gate</span></div>\
         </div>",
        r.evaluated,
        r.skipped_invalid,
        esc(&grid_pbo_text),
        esc(&med_oos_text),
        esc(&fmt_opt(raw.dsr))
    );

    // Side-by-side raw vs luck-adjusted comparison.
    let _ = writeln!(
        page,
        "<section><h2>Best Raw In-Sample vs Best Luck-Adjusted</h2>\
         <div class=\"compare\">\
         <div class=\"card\"><h3>Best raw in-sample</h3>\
         <p><b><code>{}</code></b></p>\
         <p>Return: <b>{:.2}%</b> &middot; Sharpe: <b>{:.2}</b> &middot; DSR: <b>{}</b></p>\
         <p>IS Sharpe: {} &middot; OOS Sharpe: {} &middot; Below-median OOS: {}</p></div>\
         <div class=\"card\"><h3>Best luck-adjusted / lowest-PBO</h3>\
         <p><b><code>{}</code></b></p>\
         <p>Return: <b>{:.2}%</b> &middot; Sharpe: <b>{:.2}</b> &middot; DSR: <b>{}</b></p>\
         <p>IS Sharpe: {} &middot; OOS Sharpe: {} &middot; Below-median OOS: {}</p></div>\
         </div></section>",
        esc(&raw.params),
        raw.total_return_pct,
        raw.sharpe,
        esc(&fmt_opt(raw.dsr)),
        esc(&fmt_opt(raw.is_sharpe)),
        esc(&fmt_opt(raw.oos_sharpe)),
        esc(&fmt_pct(raw.trial_pbo)),
        esc(&adj.params),
        adj.total_return_pct,
        adj.sharpe,
        esc(&fmt_opt(adj.dsr)),
        esc(&fmt_opt(adj.is_sharpe)),
        esc(&fmt_opt(adj.oos_sharpe)),
        esc(&fmt_pct(adj.trial_pbo)),
    );

    // Pure HTML/CSS heatmap when exactly 2 parameters are swept.
    if let Some(hm) = heatmap_section(r) {
        page.push_str(&hm);
    }

    // Ranked table.
    let mut ranked: Vec<&GridTrial> = r.trials.iter().collect();
    ranked.sort_by(|a, b| {
        b.luck_adjusted_score
            .total_cmp(&a.luck_adjusted_score)
            .then_with(|| a.index.cmp(&b.index))
    });
    let _ = writeln!(
        page,
        "<section><h2>Ranked Combinations (by luck-adjusted score)</h2><div class=\"scroll\"><table>\
         <thead><tr><th class=\"l\">Params</th><th>Return %</th><th>Max DD %</th><th>Sharpe</th>\
         <th>DSR</th><th>IS Sharpe</th><th>OOS Sharpe</th><th>Degrad. %</th><th>PBO %</th>\
         <th>Status</th></tr></thead><tbody>"
    );
    for t in ranked {
        let cls = if t.pbo_flagged { "bad" } else { "good" };
        let status = if t.pbo_flagged { "Flagged" } else { "OK" };
        let _ = writeln!(
            page,
            "<tr><td class=\"l\"><code>{}</code></td><td>{:.2}%</td><td>{:.2}%</td><td>{:.2}</td>\
             <td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td class=\"{cls}\">{status}</td></tr>",
            esc(&t.params),
            t.total_return_pct,
            t.max_drawdown_pct,
            t.sharpe,
            esc(&fmt_opt(t.dsr)),
            esc(&fmt_opt(t.is_sharpe)),
            esc(&fmt_opt(t.oos_sharpe)),
            esc(&fmt_pct(t.oos_degradation_pct.map(|d| d / 100.0))),
            esc(&fmt_pct(t.trial_pbo)),
        );
    }
    let _ = writeln!(page, "</tbody></table></div></section>");

    if let Some(before) = &output.tested_before {
        let _ = writeln!(
            page,
            "<section><h2>Multiple-Testing Log</h2><p>{} earlier setting(s) + {} grid trial(s) = <b>{} total tries</b> counted. {}</p></section>",
            before.settings,
            r.evaluated,
            before.tries,
            esc(before.note)
        );
    }

    if !r.notes.is_empty() {
        let items: String = r
            .notes
            .iter()
            .map(|n| format!("<li>{}</li>", esc(n)))
            .collect();
        let _ = writeln!(page, "<section><h2>Notes</h2><ul>{items}</ul></section>");
    }

    let _ = writeln!(
        page,
        "<section><h2>Notes &amp; Disclaimer</h2>\
         <p class=\"soft\">StockWise is educational trading software. Past simulated performance does not guarantee future results. High in-sample Sharpe ratios from parameter sweeps often fail out of sample.</p>\
         </section></main></body></html>"
    );
    page
}

fn heatmap_section(r: &GridReport) -> Option<String> {
    let mut keys = r.grid.params.keys();
    let row_key = keys.next()?;
    let col_key = keys.next()?;
    if keys.next().is_some() {
        return None;
    }
    let rows = r.grid.params.get(row_key)?;
    let cols = r.grid.params.get(col_key)?;
    let mut lookup: BTreeMap<(&str, &str), &GridTrial> = BTreeMap::new();
    for t in &r.trials {
        if let (Some(rv), Some(cv)) = (t.param_values.get(row_key), t.param_values.get(col_key)) {
            lookup.insert((rv.as_str(), cv.as_str()), t);
        }
    }
    let min_s = r
        .trials
        .iter()
        .map(|t| t.luck_adjusted_score)
        .fold(f64::INFINITY, f64::min);
    let max_s = r
        .trials
        .iter()
        .map(|t| t.luck_adjusted_score)
        .fold(f64::NEG_INFINITY, f64::max);
    let span = (max_s - min_s).max(1e-9);

    let mut out = String::new();
    let _ = writeln!(
        out,
        "<section><h2>Parameter Heatmap (OOS / Luck-Adjusted Score)</h2>\
         <p class=\"soft\">Rows: <code>{}</code> &middot; Columns: <code>{}</code> &middot; \
         Green = stronger luck-adjusted stability, Red = weaker or flagged.</p>\
         <div class=\"scroll\"><table class=\"heatmap\"><thead><tr><th>{} \\ {}</th>",
        esc(row_key),
        esc(col_key),
        esc(row_key),
        esc(col_key)
    );
    for c in cols {
        let _ = write!(out, "<th>{}</th>", esc(c));
    }
    let _ = writeln!(out, "</tr></thead><tbody>");
    for rv in rows {
        let _ = write!(out, "<tr><th>{}</th>", esc(rv));
        for cv in cols {
            if let Some(t) = lookup.get(&(rv.as_str(), cv.as_str())) {
                let norm = ((t.luck_adjusted_score - min_s) / span).clamp(0.0, 1.0);
                let hue = (norm * 120.0).round() as u32;
                let bg = format!("hsl({hue} 60% 85%)");
                let flag = if t.pbo_flagged { " *" } else { "" };
                let _ = write!(
                    out,
                    "<td style=\"background:{bg};color:#191919\" title=\"{}\">{:.2}{flag}<br><small>PBO {}</small></td>",
                    esc(&t.params),
                    t.luck_adjusted_score,
                    esc(&fmt_pct(t.trial_pbo))
                );
            } else {
                let _ = write!(out, "<td class=\"na\">&mdash;</td>");
            }
        }
        let _ = writeln!(out, "</tr>");
    }
    let _ = writeln!(out, "</tbody></table></div></section>");
    Some(out)
}

fn fmt_opt(v: Option<f64>) -> String {
    v.map_or_else(|| "n/a".into(), |x| format!("{x:.2}"))
}

fn fmt_opt_csv(v: Option<f64>) -> String {
    v.map_or_else(String::new, |x| format!("{x:.6}"))
}

fn fmt_pct(v: Option<f64>) -> String {
    v.map_or_else(|| "n/a".into(), |x| format!("{:.1}%", x * 100.0))
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

const GRID_STYLE: &str = "
:root{color-scheme:light;--page:#f7f7f7;--card:#ffffff;--ink:#191919;--soft:#666666;--line:#e2e2e2;--good:#0a7d5a;--bad:#b91c1c}
@media (prefers-color-scheme:dark){:root{color-scheme:dark;--page:#101010;--card:#191919;--ink:#efefef;--soft:#9c9c9c;--line:#333333;--good:#34d399;--bad:#f87171}}
*{box-sizing:border-box}
body{margin:0;background:var(--page);color:var(--ink);font:15px/1.5 system-ui,-apple-system,'Segoe UI',Roboto,sans-serif}
main{max-width:1040px;margin:0 auto;padding:24px 16px 48px}
h1{font-size:24px;margin:0 0 4px}
h2{font-size:17px;margin:0 0 12px}
h3{font-size:14px;margin:0 0 6px;color:var(--soft);text-transform:uppercase;letter-spacing:.03em}
section{background:var(--card);border:1px solid var(--line);border-radius:8px;padding:16px;margin-top:16px}
.banner.bad{border-color:var(--bad);color:var(--bad)}
.soft{color:var(--soft)}
.good{color:var(--good)}
.bad{color:var(--bad)}
.tiles{display:grid;grid-template-columns:repeat(auto-fit,minmax(140px,1fr));gap:12px;margin-top:16px}
.tile{background:var(--card);border:1px solid var(--line);border-radius:8px;padding:12px}
.tile b{display:block;font-size:20px}
.tile span{color:var(--soft);font-size:13px}
.compare{display:grid;grid-template-columns:repeat(auto-fit,minmax(260px,1fr));gap:12px}
.card{border:1px solid var(--line);border-radius:6px;padding:12px}
.scroll{overflow-x:auto}
table{border-collapse:collapse;width:100%;font-variant-numeric:tabular-nums}
th,td{padding:6px 10px;text-align:right;border-bottom:1px solid var(--line);white-space:nowrap}
th{color:var(--soft);font-weight:500;font-size:13px}
.l{text-align:left}
.heatmap td,.heatmap th{text-align:center;border:1px solid var(--line);padding:8px 10px}
.heatmap td.na{color:var(--soft);background:var(--page)}
code{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:13px}
";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::history::BarQuery;
    use crate::cli::report::BacktestArgs;
    use stockwise_engine::{
        CostModel, FillModel, FillTiming, GridSpec, PboResult, ReplayConfig, resolve_strategy_spec,
    };
    use stockwise_types::{Currency, InstrumentId, Money, Qty, RiskLimits};
    use stockwise_venues::TimeFrame;

    fn sample_output() -> (GridOutput, Run) {
        let mut p1 = BTreeMap::new();
        p1.insert("fast".into(), "5".into());
        p1.insert("slow".into(), "20".into());
        let mut p2 = BTreeMap::new();
        p2.insert("fast".into(), "10".into());
        p2.insert("slow".into(), "40".into());
        let grid = GridSpec::parse("fast=5,10;slow=20,40").unwrap();
        let report = GridReport {
            grid,
            cartesian_size: 4,
            evaluated: 2,
            skipped_invalid: 2,
            periods: 200,
            purge: 2,
            embargo: 2,
            trials: vec![
                GridTrial {
                    index: 0,
                    params: "fast=5 slow=20".into(),
                    param_values: p1,
                    total_return_pct: 12.5,
                    max_drawdown_pct: 8.2,
                    sharpe: 1.4,
                    fills: 20,
                    trades: 10,
                    win_rate: 0.6,
                    final_equity: "112500.00".into(),
                    total_fees: "50.00".into(),
                    dsr: Some(0.45),
                    is_sharpe: Some(1.6),
                    oos_sharpe: Some(0.4),
                    oos_degradation_pct: Some(75.0),
                    trial_pbo: Some(0.65),
                    wf_oos_avg_pct: None,
                    luck_adjusted_score: 0.14,
                    pbo_flagged: true,
                    rejected_reason: Some("exceeded --max-pbo".into()),
                },
                GridTrial {
                    index: 1,
                    params: "fast=10 slow=40".into(),
                    param_values: p2,
                    total_return_pct: 9.1,
                    max_drawdown_pct: 4.5,
                    sharpe: 1.1,
                    fills: 12,
                    trades: 6,
                    win_rate: 0.67,
                    final_equity: "109100.00".into(),
                    total_fees: "30.00".into(),
                    dsr: Some(0.72),
                    is_sharpe: Some(1.0),
                    oos_sharpe: Some(0.95),
                    oos_degradation_pct: Some(5.0),
                    trial_pbo: Some(0.25),
                    wf_oos_avg_pct: None,
                    luck_adjusted_score: 0.7125,
                    pbo_flagged: false,
                    rejected_reason: None,
                },
            ],
            best_raw_index: 0,
            best_raw_params: "fast=5 slow=20".into(),
            best_luck_adjusted_index: 1,
            best_luck_adjusted_params: "fast=10 slow=40".into(),
            pbo: Some(PboResult {
                pbo: 0.55,
                n_splits: 70,
                n_groups: 8,
                n_trials: 2,
                logits: vec![0.1],
                oos_sharpes: vec![0.5],
                median_oos_sharpe: 0.5,
            }),
            max_pbo: Some(0.5),
            rejected: true,
            rejection_reason: Some("grid PBO 55.0% exceeds --max-pbo 50.0%".into()),
            notes: Vec::new(),
        };
        let output = GridOutput {
            strategy: "sma-cross".into(),
            symbol: "ALPACA:AAPL".into(),
            source: "yahoo".into(),
            last_bar: "2026-12-31".into(),
            report,
            tested_before: None,
            warnings: Vec::new(),
        };
        let spec =
            resolve_strategy_spec("sma-cross", Qty::new(rust_decimal_macros::dec!(10))).unwrap();
        let args = BacktestArgs {
            strategy: "sma-cross".into(),
            others: Vec::new(),
            walkforward: false,
            cpcv: true,
            grid: Some("fast=5,10;slow=20,40".into()),
            max_pbo: Some(0.5),
            monte_carlo: None,
            fill_timing: FillTiming::default(),
            fill_model: FillModel::Fixed,
            dividends: true,
            size: None,
            cash: None,
            query: BarQuery {
                symbols: vec!["AAPL".into()],
                file: None,
                from: None,
                to: None,
                resolution: "1d".into(),
                source: None,
                own: false,
            },
            report: None,
            force: false,
        };
        let cfg = ReplayConfig {
            initial_cash: Money::new(rust_decimal_macros::dec!(100_000), Currency::USD),
            cost_model: CostModel::us_zero(),
            risk_limits: RiskLimits {
                max_order_notional: rust_decimal_macros::dec!(50_000),
                max_position_weight_pct: rust_decimal_macros::dec!(50),
                max_daily_loss: rust_decimal_macros::dec!(10_000),
                kill_switch_armed: false,
            },
            allow_short: false,
            fill_timing: FillTiming::default(),
            fill_model: FillModel::Fixed,
            dividends: Default::default(),
        };
        let ids = vec!["ALPACA:AAPL".parse::<InstrumentId>().unwrap()];
        let run = Run::new(&args, ids, spec, cfg, TimeFrame::D1, &[]);
        (output, run)
    }

    #[test]
    fn html_report_is_self_contained_with_heatmap_and_comparison() {
        let (out, run) = sample_output();
        let page = html(&out, &run);
        assert!(page.contains(GENERATOR));
        assert!(!page.contains("<script"));
        assert!(!page.contains("http://"));
        assert!(!page.contains("https://"));
        assert!(page.contains("Parameter Heatmap"));
        assert!(page.contains("Best Raw In-Sample vs Best Luck-Adjusted"));
        assert!(page.contains("fast=5 slow=20"));
        assert!(page.contains("fast=10 slow=40"));
        assert!(page.contains("REJECTED"));
    }

    #[test]
    fn csv_and_human_include_all_key_fields() {
        let (out, run) = sample_output();
        let c = csv(&out);
        assert!(c.starts_with(CSV_HEADER));
        assert!(c.contains("fast=5 slow=20"));
        assert!(c.contains("fast=10 slow=40"));
        let h = human(&out, &run);
        assert!(h.contains("Raw in-sample"));
        assert!(h.contains("Luck-adjusted"));
        assert!(h.contains("REJECTED"));
        assert!(h.contains("raw winner differs from luck-adjusted winner"));
    }

    #[test]
    fn skipped_cpcv_renders_skipped_instead_of_pass() {
        let (mut out, run) = sample_output();
        out.report.pbo = None;
        out.report.rejected = false;
        out.report.rejection_reason = None;
        out.report.max_pbo = Some(0.5);
        out.report.notes = vec!["CPCV skipped: too few bars.".into()];

        let h = human(&out, &run);
        assert!(h.contains("SKIPPED (not evaluated)"), "{h}");
        assert!(!h.contains(": PASS"), "{h}");

        let page = html(&out, &run);
        assert!(page.contains("SKIPPED"), "{page}");
        assert!(!page.contains(">PASS<"), "{page}");
        assert!(page.contains("CPCV skipped: too few bars."), "{page}");

        out.report.max_pbo = None;
        let page_no_gate = html(&out, &run);
        assert!(page_no_gate.contains(">n/a<"), "{page_no_gate}");
        assert!(!page_no_gate.contains(">PASS<"), "{page_no_gate}");
    }
}
