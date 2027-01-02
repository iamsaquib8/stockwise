//! Honest parallel parameter grid search with automatic CPCV/PBO overfitting and
//! Deflated Sharpe Ratio (DSR) luck accounting.

use crate::calendar::bars_per_year;
use crate::error::EngineError;
use crate::periods::period_starts;
use crate::replay::{
    ReplayConfig, ReplayResult, TRADING_DAYS_PER_YEAR, return_moments, run_replay_after,
};
use crate::stats::deflated_sharpe;
use crate::toml_strategy::TomlStrategySpec;
use crate::validation::{
    CPCV_GROUPS, MIN_CPCV_GROUP_PERIODS, PboResult, average_rank, combinations, cpcv_pbo_purged,
    group_ranges, sharpe_over, test_ranges, train_ranges,
};
use rayon::prelude::*;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use stockwise_types::MarketEvent;

/// Default hard cap on the Cartesian product size for a grid search.
pub const DEFAULT_MAX_GRID_COMBINATIONS: usize = 500;

/// Absolute maximum allowed even when overridden explicitly.
pub const HARD_MAX_GRID_COMBINATIONS: usize = 5_000;

/// Parameter names supported by grid search.
const KNOWN_PARAMS: &[&str] = &[
    "fast",
    "slow",
    "period",
    "oversold",
    "overbought",
    "lookback",
    "atr_period",
    "atr_stop_mult",
    "exit_after_bars",
    "wait_after_exit",
    "max_positions",
    "trailing_stop_pct",
    "stop_loss_pct",
    "take_profit_pct",
    "max_drawdown_pct",
    "drift",
    "min_trade",
];

/// Declarative parameter grid (`name -> [values]`), parsed either from `--grid`
/// or from a `[grid]` block in a strategy TOML file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GridSpec {
    /// Sorted parameter name to candidate string values.
    pub params: BTreeMap<String, Vec<String>>,
}

impl<'de> Deserialize<'de> for GridSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw: BTreeMap<String, Vec<toml::Value>> = BTreeMap::deserialize(deserializer)?;
        let mut params = BTreeMap::new();
        for (key, vals) in raw {
            let key = key.trim().to_string();
            let mut parsed = Vec::with_capacity(vals.len());
            for v in vals {
                let s = match v {
                    toml::Value::Integer(i) => i.to_string(),
                    toml::Value::Float(f) => {
                        if !f.is_finite() {
                            return Err(serde::de::Error::custom(format!(
                                "non-finite grid value for `{key}`"
                            )));
                        }
                        f.to_string()
                    }
                    toml::Value::String(s) => s.trim().to_string(),
                    other => {
                        return Err(serde::de::Error::custom(format!(
                            "grid value for `{key}` must be a number or string, got {}",
                            other.type_str()
                        )));
                    }
                };
                if s.is_empty() {
                    return Err(serde::de::Error::custom(format!(
                        "empty grid value for `{key}`"
                    )));
                }
                if !parsed.contains(&s) {
                    parsed.push(s);
                }
            }
            if parsed.is_empty() {
                return Err(serde::de::Error::custom(format!(
                    "grid parameter `{key}` must list at least one value"
                )));
            }
            params.insert(key, parsed);
        }
        Self::validate_map(&params).map_err(serde::de::Error::custom)?;
        Ok(Self { params })
    }
}

impl GridSpec {
    /// Parse a CLI grid string such as `"fast=10,20,30;slow=50,100,200"`.
    pub fn parse(raw: &str) -> Result<Self, EngineError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(EngineError::InvalidParameter {
                name: "grid",
                detail:
                    "grid specification cannot be empty; expected e.g. \"fast=10,20;slow=50,100\""
                        .into(),
            });
        }
        let mut params: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for clause in trimmed.split(';') {
            let clause = clause.trim();
            if clause.is_empty() {
                continue;
            }
            let (key, rhs) =
                clause
                    .split_once('=')
                    .ok_or_else(|| EngineError::InvalidParameter {
                        name: "grid",
                        detail: format!(
                            "invalid clause `{clause}`; expected `param=val1,val2,...`"
                        ),
                    })?;
            let key = key.trim().to_string();
            if key.is_empty() {
                return Err(EngineError::InvalidParameter {
                    name: "grid",
                    detail: format!("empty parameter name in clause `{clause}`"),
                });
            }
            let mut values = Vec::new();
            for part in rhs.split(',') {
                let v = part.trim().to_string();
                if v.is_empty() {
                    return Err(EngineError::InvalidParameter {
                        name: "grid",
                        detail: format!("empty value for parameter `{key}` in `{clause}`"),
                    });
                }
                if !values.contains(&v) {
                    values.push(v);
                }
            }
            if values.is_empty() {
                return Err(EngineError::InvalidParameter {
                    name: "grid",
                    detail: format!("parameter `{key}` must list at least one value"),
                });
            }
            if params.insert(key.clone(), values).is_some() {
                return Err(EngineError::InvalidParameter {
                    name: "grid",
                    detail: format!("duplicate parameter `{key}` in grid specification"),
                });
            }
        }
        Self::validate_map(&params).map_err(|detail| EngineError::InvalidParameter {
            name: "grid",
            detail,
        })?;
        Ok(Self { params })
    }

    fn validate_map(params: &BTreeMap<String, Vec<String>>) -> Result<(), String> {
        if params.is_empty() {
            return Err("grid must specify at least one parameter".into());
        }
        for key in params.keys() {
            if !KNOWN_PARAMS.contains(&key.as_str()) {
                return Err(format!(
                    "unknown grid parameter `{key}`; supported: {}",
                    KNOWN_PARAMS.join(", ")
                ));
            }
        }
        Ok(())
    }

    /// Total Cartesian product size (saturating at `usize::MAX`).
    #[must_use]
    pub fn cartesian_size(&self) -> usize {
        self.params
            .values()
            .fold(1usize, |acc, vals| acc.saturating_mul(vals.len()))
    }

    /// Canonical CLI text representation, e.g. `"fast=10,20;slow=50,100"`.
    #[must_use]
    pub fn to_cli_string(&self) -> String {
        self.params
            .iter()
            .map(|(k, vals)| format!("{k}={}", vals.join(",")))
            .collect::<Vec<_>>()
            .join(";")
    }
}

/// Apply one parameter override to a strategy spec.
pub fn apply_param(spec: &mut TomlStrategySpec, key: &str, value: &str) -> Result<(), EngineError> {
    let parse_usize = |name: &'static str| {
        value
            .parse::<usize>()
            .map_err(|_| EngineError::InvalidParameter {
                name,
                detail: format!("expected non-negative integer for `{key}`, got `{value}`"),
            })
    };
    let parse_f64 = |name: &'static str| {
        let v = value
            .parse::<f64>()
            .map_err(|_| EngineError::InvalidParameter {
                name,
                detail: format!("expected number for `{key}`, got `{value}`"),
            })?;
        if !v.is_finite() {
            return Err(EngineError::InvalidParameter {
                name,
                detail: format!("expected finite number for `{key}`, got `{value}`"),
            });
        }
        Ok(v)
    };
    match key {
        "fast" => spec.fast = Some(parse_usize("fast")?),
        "slow" => spec.slow = Some(parse_usize("slow")?),
        "period" => spec.period = Some(parse_usize("period")?),
        "oversold" => spec.oversold = Some(parse_f64("oversold")?),
        "overbought" => spec.overbought = Some(parse_f64("overbought")?),
        "lookback" => spec.lookback = Some(parse_usize("lookback")?),
        "atr_period" => spec.atr_period = Some(parse_usize("atr_period")?),
        "atr_stop_mult" => spec.atr_stop_mult = Some(parse_f64("atr_stop_mult")?),
        "exit_after_bars" => spec.exit_after_bars = Some(parse_usize("exit_after_bars")?),
        "wait_after_exit" => spec.wait_after_exit = Some(parse_usize("wait_after_exit")?),
        "max_positions" => spec.max_positions = Some(parse_usize("max_positions")?),
        "trailing_stop_pct" => spec.trailing_stop_pct = Some(value.to_string()),
        "stop_loss_pct" => spec.stop_loss_pct = Some(value.to_string()),
        "take_profit_pct" => spec.take_profit_pct = Some(value.to_string()),
        "max_drawdown_pct" => spec.max_drawdown_pct = Some(value.to_string()),
        "drift" => spec.drift = Some(value.to_string()),
        "min_trade" => spec.min_trade = Some(value.to_string()),
        _ => {
            return Err(EngineError::InvalidParameter {
                name: "grid",
                detail: format!("unknown grid parameter `{key}`"),
            });
        }
    }
    Ok(())
}

/// Valid expanded parameter combinations ready to run.
#[derive(Debug, Clone)]
pub struct ExpandedGrid {
    /// Parameter combinations `(spec, overridden_values)`.
    pub combinations: Vec<(TomlStrategySpec, BTreeMap<String, String>)>,
    /// Total Cartesian product size before filtering invalid/duplicate combos.
    pub cartesian_size: usize,
    /// Number of combinations skipped because they failed strategy validation (e.g. `fast >= slow`).
    pub skipped_invalid: usize,
}

/// Expand `grid` over `base`, enforcing `max_combinations` on the Cartesian product.
pub fn expand_grid(
    base: &TomlStrategySpec,
    grid: &GridSpec,
    max_combinations: usize,
) -> Result<ExpandedGrid, EngineError> {
    let cap = max_combinations.min(HARD_MAX_GRID_COMBINATIONS);
    let total = grid.cartesian_size();
    if total == 0 {
        return Err(EngineError::InvalidParameter {
            name: "grid",
            detail: "grid produced zero combinations".into(),
        });
    }
    if total > cap {
        return Err(EngineError::InvalidParameter {
            name: "grid",
            detail: format!(
                "grid has {total} combinations, exceeding the limit of {cap}; narrow the ranges or raise the cap"
            ),
        });
    }

    let axes: Vec<(&String, &Vec<String>)> = grid.params.iter().collect();
    let mut combos: Vec<BTreeMap<String, String>> = vec![BTreeMap::new()];
    for (key, vals) in axes {
        let mut next = Vec::with_capacity(combos.len() * vals.len());
        for existing in &combos {
            for val in vals {
                let mut m = existing.clone();
                m.insert(key.clone(), val.clone());
                next.push(m);
            }
        }
        combos = next;
    }

    let mut out: Vec<(TomlStrategySpec, BTreeMap<String, String>)> = Vec::new();
    let mut seen_settings: BTreeSet<String> = BTreeSet::new();
    let mut skipped_invalid = 0usize;

    for overrides in combos {
        let mut candidate = base.clone();
        // Never keep the `[grid]` block inside individual evaluated child specs.
        candidate.grid = None;
        for (k, v) in &overrides {
            apply_param(&mut candidate, k, v)?;
        }
        if candidate.clone().build().is_err() {
            skipped_invalid += 1;
            continue;
        }
        // `params_label()` omits `max_drawdown_pct` and `min_trade`, so deduplicate on
        // the full canonical `test_settings()` string instead.
        let (key, _) = candidate.test_settings();
        if !seen_settings.insert(key) {
            continue;
        }
        out.push((candidate, overrides));
    }

    if out.is_empty() {
        return Err(EngineError::InvalidParameter {
            name: "grid",
            detail: format!(
                "all {total} grid combinations were invalid for strategy `{}`",
                base.name
            ),
        });
    }

    Ok(ExpandedGrid {
        combinations: out,
        cartesian_size: total,
        skipped_invalid,
    })
}

/// Configuration for [`run_grid_search`].
#[derive(Debug, Clone)]
pub struct GridConfig {
    /// Run CPCV/PBO across the full grid.
    pub cpcv: bool,
    /// Optional maximum allowed PBO in `[0.0, 1.0]`. Combos/grid exceeding it are flagged/rejected.
    pub max_pbo: Option<f64>,
    /// Hard cap on the Cartesian product size.
    pub max_combinations: usize,
    /// Also compute IS/OOS walk-forward summary per combo when history permits.
    pub walkforward: bool,
}

impl Default for GridConfig {
    fn default() -> Self {
        Self {
            cpcv: true,
            max_pbo: None,
            max_combinations: DEFAULT_MAX_GRID_COMBINATIONS,
            walkforward: false,
        }
    }
}

/// Metrics for one evaluated parameter combination in a grid search.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GridTrial {
    /// Deterministic index in the expanded grid.
    pub index: usize,
    /// Effective parameters label, e.g. `"fast=10 slow=50"`.
    pub params: String,
    /// Swept parameter name -> value map (for heatmap axes and CSV/JSON).
    pub param_values: BTreeMap<String, String>,
    /// Full-sample total return (percent).
    pub total_return_pct: f64,
    /// Maximum drawdown (percent, non-negative).
    pub max_drawdown_pct: f64,
    /// Annualised Sharpe ratio after shared warm-up (`0.0` when the combo never traded).
    pub sharpe: f64,
    /// Number of fills.
    pub fills: usize,
    /// Number of closed trades.
    pub trades: usize,
    /// Closed-trade win rate in `[0.0, 1.0]`.
    pub win_rate: f64,
    /// Exact Decimal final equity as string.
    pub final_equity: String,
    /// Exact Decimal total fees as string.
    pub total_fees: String,
    /// Deflated Sharpe Ratio corrected for the full grid trial count.
    pub dsr: Option<f64>,
    /// Mean in-sample annualised Sharpe ratio across CPCV splits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_sharpe: Option<f64>,
    /// Mean out-of-sample annualised Sharpe ratio across CPCV splits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oos_sharpe: Option<f64>,
    /// Relative degradation from IS to OOS Sharpe (percent; positive = degraded).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oos_degradation_pct: Option<f64>,
    /// Fraction of CPCV splits where this combo ranked at or below median OOS.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trial_pbo: Option<f64>,
    /// Mean OOS return from walk-forward folds (when `--walkforward` is set).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wf_oos_avg_pct: Option<f64>,
    /// Luck-adjusted ranking score used to pick the best non-overfit combination.
    pub luck_adjusted_score: f64,
    /// Whether this combination exceeded `--max-pbo` or failed stability checks.
    pub pbo_flagged: bool,
    /// Reason for flagging/rejection, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rejected_reason: Option<String>,
}

/// Complete honest parameter grid search report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GridReport {
    /// Parameter specification used for the sweep.
    pub grid: GridSpec,
    /// Total Cartesian product size before filtering.
    pub cartesian_size: usize,
    /// Number of valid combinations evaluated.
    pub evaluated: usize,
    /// Number of invalid combinations skipped (e.g. `fast >= slow`).
    pub skipped_invalid: usize,
    /// Periods evaluated after dropping the longest warm-up.
    pub periods: usize,
    /// Periods purged before each CPCV test group.
    pub purge: usize,
    /// Periods embargoed after each CPCV test group.
    pub embargo: usize,
    /// All evaluated combinations in deterministic index order.
    pub trials: Vec<GridTrial>,
    /// Index of the best raw in-sample Sharpe combination.
    pub best_raw_index: usize,
    /// Params label of the best raw in-sample combination.
    pub best_raw_params: String,
    /// Index of the best luck-adjusted / lowest-PBO combination.
    pub best_luck_adjusted_index: usize,
    /// Params label of the best luck-adjusted / lowest-PBO combination.
    pub best_luck_adjusted_params: String,
    /// Grid-level CPCV / Probability of Backtest Overfitting summary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pbo: Option<PboResult>,
    /// Maximum allowed PBO threshold requested via `--max-pbo`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_pbo: Option<f64>,
    /// True when grid-level PBO exceeded `max_pbo`.
    pub rejected: bool,
    /// Explanation when `rejected` is true.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rejection_reason: Option<String>,
    /// Optional notes (e.g. if CPCV was skipped due to short history).
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub notes: Vec<String>,
}

/// Full output of [`run_grid_search`], bundling the report with individual specs
/// and replay results so callers can log every trial in `tested` without re-running.
pub struct GridEvaluation {
    /// Summary report for display, JSON, CSV, and HTML.
    pub report: GridReport,
    /// Individual evaluated specs and replay results in matching index order.
    pub runs: Vec<(TomlStrategySpec, ReplayResult)>,
}

/// Execute a parallel honest parameter grid search over shared in-memory `events`.
pub fn run_grid_search<F>(
    base: &TomlStrategySpec,
    grid: &GridSpec,
    earlier: &[MarketEvent],
    events: &[MarketEvent],
    replay_cfg: &ReplayConfig,
    grid_cfg: &GridConfig,
    on_progress: F,
) -> Result<GridEvaluation, EngineError>
where
    F: Fn(usize, usize) + Sync,
{
    if let Some(max_pbo) = grid_cfg.max_pbo
        && (!max_pbo.is_finite() || !(0.0..=1.0).contains(&max_pbo))
    {
        return Err(EngineError::InvalidParameter {
            name: "max_pbo",
            detail: format!("must be between 0.0 and 1.0, got {max_pbo}"),
        });
    }

    let expanded = expand_grid(base, grid, grid_cfg.max_combinations)?;
    let total_valid = expanded.combinations.len();
    let shared_warmup = expanded
        .combinations
        .iter()
        .map(|(s, _)| s.warmup_bars())
        .max()
        .unwrap_or(0)
        .saturating_sub(period_starts(earlier).len());

    type GridRunItem = (TomlStrategySpec, BTreeMap<String, String>, ReplayResult);
    let done = AtomicUsize::new(0);
    let results: Vec<Result<GridRunItem, EngineError>> = expanded
        .combinations
        .par_iter()
        .map(|(variant, overrides)| {
            let cfg = variant.config(replay_cfg)?;
            let mut strat = variant.build_warm(earlier, cfg.initial_cash)?;
            let res = run_replay_after(strat.as_mut(), earlier, events, &cfg)?;
            let n = done.fetch_add(1, Ordering::Relaxed) + 1;
            on_progress(n, total_valid);
            Ok((variant.clone(), overrides.clone(), res))
        })
        .collect();

    let mut runs: Vec<(TomlStrategySpec, ReplayResult)> = Vec::with_capacity(total_valid);
    let mut overrides_list: Vec<BTreeMap<String, String>> = Vec::with_capacity(total_valid);
    for item in results {
        let (spec, ov, res) = item?;
        runs.push((spec, res));
        overrides_list.push(ov);
    }

    let yearly = bars_per_year(events).sqrt();
    let mut series_list: Vec<Vec<f64>> = Vec::with_capacity(total_valid);
    let mut moments = Vec::with_capacity(total_valid);
    for (_, res) in &runs {
        let all = res.period_returns();
        let sliced = all.get(shared_warmup..).unwrap_or(&[]).to_vec();
        let m = return_moments(&sliced);
        moments.push(m);
        series_list.push(sliced);
    }
    let periods = series_list.first().map_or(0, Vec::len);

    // Compute per-trial Deflated Sharpe Ratio penalized by total grid trials.
    let n_trials = runs.len();
    let ratios: Vec<f64> = moments
        .iter()
        .map(|m| m.as_ref().map_or(0.0, |m| m.sharpe))
        .collect();
    let mean_ratio = ratios.iter().sum::<f64>() / n_trials.max(1) as f64;
    let spread = (ratios.iter().map(|s| (s - mean_ratio).powi(2)).sum::<f64>()
        / (n_trials.max(2) - 1) as f64)
        .sqrt();

    let dsrs: Vec<Option<f64>> = moments
        .iter()
        .map(|m| {
            m.as_ref()
                .and_then(|m| deflated_sharpe(m.sharpe, spread, n_trials, periods, m.skew, m.kurt))
        })
        .collect();

    let mut notes = Vec::new();
    let mut purge = 0usize;
    let mut embargo = 0usize;
    let mut pbo_opt: Option<PboResult> = None;
    let mut per_trial_is: Vec<Option<f64>> = vec![None; n_trials];
    let mut per_trial_oos: Vec<Option<f64>> = vec![None; n_trials];
    let mut per_trial_deg: Vec<Option<f64>> = vec![None; n_trials];
    let mut per_trial_pbo: Vec<Option<f64>> = vec![None; n_trials];

    if grid_cfg.cpcv {
        let needed = CPCV_GROUPS * MIN_CPCV_GROUP_PERIODS;
        let mut distinct: Vec<&Vec<f64>> = Vec::new();
        for (series, m) in series_list.iter().zip(&moments) {
            if m.is_some() && !distinct.contains(&series) {
                distinct.push(series);
            }
        }
        if n_trials < 2 {
            notes.push("CPCV skipped: need at least 2 valid parameter combinations.".into());
        } else if periods < needed {
            notes.push(format!(
                "CPCV skipped: need at least {needed} post-warmup periods, got {periods}."
            ));
        } else if distinct.len() < 2 {
            notes.push(format!(
                "CPCV skipped: only {} of {n_trials} combinations had distinct returns after warm-up.",
                distinct.len()
            ));
        } else {
            let gap = periods.div_ceil(100);
            purge = gap;
            embargo = gap;
            if let Some(mut pbo) = cpcv_pbo_purged(&series_list, CPCV_GROUPS, gap, gap) {
                let factor = yearly / TRADING_DAYS_PER_YEAR.sqrt();
                if factor != 1.0 {
                    pbo.oos_sharpes.iter_mut().for_each(|s| *s *= factor);
                    pbo.median_oos_sharpe *= factor;
                }
                let groups = group_ranges(periods, CPCV_GROUPS);
                let splits = combinations(CPCV_GROUPS, CPCV_GROUPS / 2);
                let mut is_sums = vec![0.0_f64; n_trials];
                let mut oos_sums = vec![0.0_f64; n_trials];
                let mut below_med = vec![0usize; n_trials];
                let mut split_count = 0usize;

                for test in &splits {
                    let tr = train_ranges(&groups, test, gap, gap);
                    let te = test_ranges(&groups, test);
                    if tr.is_empty() || te.is_empty() {
                        continue;
                    }
                    let oos_sr: Vec<f64> = series_list
                        .iter()
                        .map(|s| sharpe_over(s, &te) * factor)
                        .collect();
                    let is_sr: Vec<f64> = series_list
                        .iter()
                        .map(|s| sharpe_over(s, &tr) * factor)
                        .collect();
                    for i in 0..n_trials {
                        is_sums[i] += is_sr[i];
                        oos_sums[i] += oos_sr[i];
                        let rank = average_rank(&oos_sr, i);
                        let omega = (rank / (n_trials as f64 + 1.0)).clamp(1e-12, 1.0 - 1e-12);
                        if omega <= 0.5 {
                            below_med[i] += 1;
                        }
                    }
                    split_count += 1;
                }

                if split_count > 0 {
                    for i in 0..n_trials {
                        let is_m = is_sums[i] / split_count as f64;
                        let oos_m = oos_sums[i] / split_count as f64;
                        let deg = if is_m.abs() > 1e-9 && is_m > 0.0 {
                            Some(((is_m - oos_m) / is_m) * 100.0)
                        } else {
                            None
                        };
                        per_trial_is[i] = Some(is_m);
                        per_trial_oos[i] = Some(oos_m);
                        per_trial_deg[i] = deg;
                        per_trial_pbo[i] = Some(below_med[i] as f64 / split_count as f64);
                    }
                }
                pbo_opt = Some(pbo);
            } else {
                notes.push("CPCV skipped: insufficient valid split data to compute PBO.".into());
            }
        }
    }

    // Optional walk-forward OOS average return per combo (only when explicitly requested).
    let wf_oos: Vec<Option<f64>> = if grid_cfg.walkforward && period_starts(events).len() >= 40 {
        let all_events: Vec<MarketEvent> = [earlier, events].concat();
        let days = period_starts(events).len();
        let test_len = (days / 5).max(10);
        let train_len = (days / 2).max(20);
        let wf_res: Vec<Option<f64>> = runs
            .par_iter()
            .map(|(spec, _)| {
                let cfg = spec.config(replay_cfg).ok()?;
                crate::validation::run_walk_forward(
                    &all_events,
                    earlier.len(),
                    train_len,
                    test_len,
                    test_len,
                    &cfg,
                    |before| spec.build_warm(before, cfg.initial_cash),
                )
                .ok()
                .map(|wf| wf.avg_oos_return_pct)
            })
            .collect();
        wf_res
    } else {
        vec![None; n_trials]
    };

    // Grid-level rejection check.
    let (rejected, rejection_reason) = match (&pbo_opt, grid_cfg.max_pbo) {
        (Some(pbo), Some(threshold)) if pbo.pbo > threshold => (
            true,
            Some(format!(
                "grid PBO {:.1}% exceeds --max-pbo {:.1}%",
                pbo.pbo * 100.0,
                threshold * 100.0
            )),
        ),
        (None, Some(threshold)) => {
            notes.push(format!(
                "Max PBO gate ({:.1}%) was not evaluated because CPCV was skipped.",
                threshold * 100.0
            ));
            (false, None)
        }
        _ => (false, None),
    };

    let mut trials = Vec::with_capacity(n_trials);
    for i in 0..n_trials {
        let (spec, res) = &runs[i];
        let sharpe = moments[i].as_ref().map_or(0.0, |m| m.sharpe) * yearly;
        let dsr = dsrs[i];
        let is_sharpe = per_trial_is[i];
        let oos_sharpe = per_trial_oos[i];
        let trial_pbo = per_trial_pbo[i];
        let luck_adjusted_score = match (oos_sharpe, trial_pbo) {
            (Some(oos), Some(tp)) => {
                let stability = (1.0 - tp).clamp(0.0, 1.0);
                if oos >= 0.0 { oos * stability } else { oos }
            }
            _ => {
                let d = dsr.unwrap_or(0.0).clamp(0.0, 1.0);
                if sharpe >= 0.0 { sharpe * d } else { sharpe }
            }
        };

        let mut pbo_flagged = false;
        let mut rejected_reason = None;
        if let Some(threshold) = grid_cfg.max_pbo {
            if let Some(tp) = trial_pbo
                && tp > threshold
            {
                pbo_flagged = true;
                rejected_reason = Some(format!(
                    "combo below-median OOS rate {:.1}% exceeds --max-pbo {:.1}%",
                    tp * 100.0,
                    threshold * 100.0
                ));
            } else if rejected {
                pbo_flagged = true;
                rejected_reason.clone_from(&rejection_reason);
            }
        }

        trials.push(GridTrial {
            index: i,
            params: trial_label(spec, &overrides_list[i]),
            param_values: overrides_list[i].clone(),
            total_return_pct: res.total_return_pct,
            max_drawdown_pct: res.max_drawdown_pct,
            sharpe,
            fills: res.fills.len(),
            trades: res.trades,
            win_rate: res.win_rate.unwrap_or(0.0),
            final_equity: res.final_equity.round_dp(2).to_string(),
            total_fees: res.total_fees.round_dp(2).to_string(),
            dsr,
            is_sharpe,
            oos_sharpe,
            oos_degradation_pct: per_trial_deg[i],
            trial_pbo,
            wf_oos_avg_pct: wf_oos[i],
            luck_adjusted_score,
            pbo_flagged,
            rejected_reason,
        });
    }

    let best_raw_index = (0..trials.len())
        .filter(|&i| moments[i].is_some())
        .reduce(|b, i| {
            if trials[i].sharpe > trials[b].sharpe {
                i
            } else {
                b
            }
        })
        .unwrap_or(0);

    let best_luck_adjusted_index = (0..trials.len())
        .filter(|&i| moments[i].is_some())
        .reduce(|b, i| {
            let cmp = trials[i]
                .luck_adjusted_score
                .total_cmp(&trials[b].luck_adjusted_score);
            if cmp.is_gt() { i } else { b }
        })
        .unwrap_or(0);

    let report = GridReport {
        grid: grid.clone(),
        cartesian_size: expanded.cartesian_size,
        evaluated: trials.len(),
        skipped_invalid: expanded.skipped_invalid,
        periods,
        purge,
        embargo,
        best_raw_params: trials[best_raw_index].params.clone(),
        best_luck_adjusted_params: trials[best_luck_adjusted_index].params.clone(),
        best_raw_index,
        best_luck_adjusted_index,
        trials,
        pbo: pbo_opt,
        max_pbo: grid_cfg.max_pbo,
        rejected,
        rejection_reason,
        notes,
    };

    Ok(GridEvaluation { report, runs })
}

/// Display label for one grid trial, appending swept keys that `params_label()` omits.
fn trial_label(spec: &TomlStrategySpec, overrides: &BTreeMap<String, String>) -> String {
    let mut label = spec.params_label();
    for key in ["min_trade", "max_drawdown_pct"] {
        if let Some(val) = overrides.get(key) {
            label.push_str(&format!(" {key}={}", val.trim()));
        }
    }
    label
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::costs::CostModel;
    use crate::toml_strategy::resolve_strategy_spec;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use stockwise_types::{Bar, Currency, InstrumentId, Money, Price, Qty, RiskLimits};

    fn synthetic_events(n: usize) -> Vec<MarketEvent> {
        let id: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let day_ns = 86_400_i64 * 1_000_000_000;
        let base_ts = 1_700_000_000_i64 * 1_000_000_000;
        (0..n)
            .map(|i| {
                let t = i as f64;
                let px = 100.0 + 0.08 * t + 12.0 * (t * 0.17).sin() + 4.0 * (t * 0.07).cos();
                let d = Decimal::try_from(px.max(10.0)).unwrap().round_dp(2);
                let open = Price::try_new(d).unwrap();
                let high = Price::try_new(d + dec!(1.0)).unwrap();
                let low = Price::try_new((d - dec!(1.0)).max(dec!(1.0))).unwrap();
                let close = open;
                let ts = base_ts + i as i64 * day_ns;
                MarketEvent::Bar(Bar {
                    instrument: id.clone(),
                    open_ts_ns: ts,
                    close_ts_ns: ts + day_ns - 1,
                    open,
                    high,
                    low,
                    close,
                    volume: dec!(1_000_000),
                })
            })
            .collect()
    }

    fn cfg() -> ReplayConfig {
        ReplayConfig {
            initial_cash: Money::new(dec!(100_000), Currency::USD),
            cost_model: CostModel::us_zero(),
            risk_limits: RiskLimits {
                max_order_notional: dec!(50_000),
                max_position_weight_pct: dec!(50),
                max_daily_loss: dec!(10_000),
                kill_switch_armed: false,
            },
            allow_short: false,
            fill_timing: crate::sim::FillTiming::default(),
            fill_model: crate::FillModel::Fixed,
            dividends: Default::default(),
        }
    }

    #[test]
    fn parses_cli_grid_and_deduplicates_values() {
        let spec = GridSpec::parse("fast = 5, 10, 5 ; slow = 20, 40").unwrap();
        assert_eq!(spec.params.get("fast").unwrap(), &vec!["5", "10"]);
        assert_eq!(spec.params.get("slow").unwrap(), &vec!["20", "40"]);
        assert_eq!(spec.cartesian_size(), 4);
        assert_eq!(spec.to_cli_string(), "fast=5,10;slow=20,40");
    }

    #[test]
    fn rejects_bad_cli_grids() {
        assert!(GridSpec::parse("").is_err());
        assert!(GridSpec::parse("fast").is_err());
        assert!(GridSpec::parse("unknown=1,2").is_err());
        assert!(GridSpec::parse("fast=1,2;fast=3,4").is_err());
        assert!(GridSpec::parse("fast=").is_err());
    }

    #[test]
    fn deserializes_toml_grid_block() {
        let raw = r#"
name = "grid-sma"
kind = "sma_cross"
order_qty = "10"
fast = 10
slow = 30

[grid]
fast = [5, 10, 15]
slow = [20, 30, 40]
"#;
        let spec: TomlStrategySpec = toml::from_str(raw).unwrap();
        let grid = spec.grid.expect("grid block parsed");
        assert_eq!(grid.cartesian_size(), 9);
        assert_eq!(grid.params["fast"], vec!["5", "10", "15"]);
    }

    #[test]
    fn enforces_cartesian_cap_and_skips_invalid_combos() {
        let base = resolve_strategy_spec("sma-cross", Qty::new(dec!(10))).unwrap();
        let huge = GridSpec::parse("fast=1,2,3,4,5,6;slow=10,20,30,40,50,60").unwrap();
        assert!(expand_grid(&base, &huge, 10).is_err());

        let mixed = GridSpec::parse("fast=10,20,30;slow=15,25,40").unwrap();
        let expanded = expand_grid(&base, &mixed, 50).unwrap();
        assert_eq!(expanded.cartesian_size, 9);
        assert!(expanded.skipped_invalid > 0);
        for (s, _) in &expanded.combinations {
            assert!(s.fast.unwrap() < s.slow.unwrap());
        }
    }

    #[test]
    fn parallel_grid_search_is_deterministic_and_computes_pbo_and_dsr() {
        let base = resolve_strategy_spec("sma-cross", Qty::new(dec!(10))).unwrap();
        let grid = GridSpec::parse("fast=5,10,15;slow=25,40,60").unwrap();
        let events = synthetic_events(220);
        let grid_cfg = GridConfig {
            cpcv: true,
            max_pbo: None,
            max_combinations: DEFAULT_MAX_GRID_COMBINATIONS,
            walkforward: false,
        };
        let a = run_grid_search(&base, &grid, &[], &events, &cfg(), &grid_cfg, |_, _| {}).unwrap();
        let b = run_grid_search(&base, &grid, &[], &events, &cfg(), &grid_cfg, |_, _| {}).unwrap();
        assert_eq!(a.report, b.report);
        assert_eq!(a.report.evaluated, 9);
        let pbo = a.report.pbo.as_ref().expect("pbo computed");
        assert!((0.0..=1.0).contains(&pbo.pbo));
        assert!(a.report.trials.iter().all(|t| t.is_sharpe.is_some()));
        assert!(a.report.trials.iter().all(|t| t.oos_sharpe.is_some()));
        assert!(a.report.trials.iter().all(|t| t.trial_pbo.is_some()));
    }

    fn choppy_events(n: usize) -> Vec<MarketEvent> {
        let id: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let day_ns = 86_400_i64 * 1_000_000_000;
        let base_ts = 1_700_000_000_i64 * 1_000_000_000;
        (0..n)
            .map(|i| {
                let t = i as f64;
                let wave = if (i / 45) % 2 == 0 {
                    18.0 * (t * 0.14).sin() + 6.0 * (t * 0.43).cos()
                } else {
                    14.0 * (t * 0.55).sin() - 10.0 * (t * 0.21).cos()
                };
                let px = (100.0 + wave).max(10.0);
                let d = Decimal::try_from(px).unwrap().round_dp(2);
                let open = Price::try_new(d).unwrap();
                let high = Price::try_new(d + dec!(1.0)).unwrap();
                let low = Price::try_new((d - dec!(1.0)).max(dec!(1.0))).unwrap();
                let close = open;
                let ts = base_ts + i as i64 * day_ns;
                MarketEvent::Bar(Bar {
                    instrument: id.clone(),
                    open_ts_ns: ts,
                    close_ts_ns: ts + day_ns - 1,
                    open,
                    high,
                    low,
                    close,
                    volume: dec!(1_000_000),
                })
            })
            .collect()
    }

    #[test]
    fn max_pbo_flags_and_rejects_overfit_grid() {
        let base = resolve_strategy_spec("sma-cross", Qty::new(dec!(10))).unwrap();
        let grid = GridSpec::parse("fast=5,10,15;slow=25,40,60").unwrap();
        let events = choppy_events(320);
        let grid_cfg = GridConfig {
            cpcv: true,
            max_pbo: Some(0.0),
            max_combinations: DEFAULT_MAX_GRID_COMBINATIONS,
            walkforward: false,
        };
        let eval =
            run_grid_search(&base, &grid, &[], &events, &cfg(), &grid_cfg, |_, _| {}).unwrap();
        let pbo = eval.report.pbo.as_ref().expect("pbo computed");
        assert!(
            pbo.pbo > 0.0,
            "expected synthetic grid PBO > 0.0, got {}",
            pbo.pbo
        );
        assert!(eval.report.rejected);
        assert!(eval.report.rejection_reason.is_some());
        assert!(eval.report.trials.iter().any(|t| t.pbo_flagged));
    }

    #[test]
    fn dsr_penalizes_larger_trial_counts() {
        let base = resolve_strategy_spec("sma-cross", Qty::new(dec!(10))).unwrap();
        let small = GridSpec::parse("fast=5,10;slow=25,40").unwrap();
        let large = GridSpec::parse("fast=5,8,10,12,15;slow=25,35,40,50,60").unwrap();
        let events = synthetic_events(220);
        let gcfg = GridConfig::default();
        let s = run_grid_search(&base, &small, &[], &events, &cfg(), &gcfg, |_, _| {}).unwrap();
        let l = run_grid_search(&base, &large, &[], &events, &cfg(), &gcfg, |_, _| {}).unwrap();
        let sd = s.report.trials[s.report.best_raw_index]
            .dsr
            .expect("small grid best DSR computed");
        let ld = l.report.trials[l.report.best_raw_index]
            .dsr
            .expect("large grid best DSR computed");
        assert!(
            ld <= sd + 1e-6,
            "expected larger grid DSR ({ld}) <= smaller grid DSR ({sd})"
        );
    }

    #[test]
    fn expand_grid_preserves_max_drawdown_pct_and_min_trade_sweeps() {
        let base = resolve_strategy_spec("sma-cross", Qty::new(dec!(10))).unwrap();
        let dd_grid = GridSpec::parse("max_drawdown_pct=5,10,15").unwrap();
        let expanded = expand_grid(&base, &dd_grid, 50).unwrap();
        assert_eq!(expanded.combinations.len(), 3);
        let labels: Vec<String> = expanded
            .combinations
            .iter()
            .map(|(s, ov)| trial_label(s, ov))
            .collect();
        assert_eq!(
            labels,
            vec![
                "fast=10 slow=30 max_drawdown_pct=5",
                "fast=10 slow=30 max_drawdown_pct=10",
                "fast=10 slow=30 max_drawdown_pct=15",
            ]
        );

        let dup_dd = GridSpec::parse("max_drawdown_pct=5,5.0,10").unwrap();
        let expanded_dup = expand_grid(&base, &dup_dd, 50).unwrap();
        assert_eq!(expanded_dup.combinations.len(), 2);

        let reb_toml = r#"
name = "basket"
kind = "rebalance"
every = "month"

[weights]
"ALPACA:AAPL" = "50%"
"ALPACA:MSFT" = "50%"
"#;
        let reb_base: TomlStrategySpec = toml::from_str(reb_toml).unwrap();
        let mt_grid = GridSpec::parse("min_trade=0.5%,1%,2%").unwrap();
        let reb_expanded = expand_grid(&reb_base, &mt_grid, 50).unwrap();
        assert_eq!(reb_expanded.combinations.len(), 3);
    }

    #[test]
    fn short_history_skips_cpcv_and_notes_max_pbo_not_evaluated() {
        let base = resolve_strategy_spec("sma-cross", Qty::new(dec!(10))).unwrap();
        let grid = GridSpec::parse("fast=5,10;slow=20,30").unwrap();
        let events = synthetic_events(60);
        let grid_cfg = GridConfig {
            cpcv: true,
            max_pbo: Some(0.5),
            max_combinations: DEFAULT_MAX_GRID_COMBINATIONS,
            walkforward: false,
        };
        let eval =
            run_grid_search(&base, &grid, &[], &events, &cfg(), &grid_cfg, |_, _| {}).unwrap();
        assert!(eval.report.pbo.is_none());
        assert!(!eval.report.rejected);
        assert!(
            eval.report
                .notes
                .iter()
                .any(|n| n.contains("was not evaluated"))
        );
    }
}
