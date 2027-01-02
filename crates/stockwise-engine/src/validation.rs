//! Walk-forward validation, Combinatorially Purged Cross-Validation (CPCV / PBO),
//! and deterministic bootstrap Monte Carlo stress testing.

use crate::calendar::bars_per_year;
use crate::error::EngineError;
use crate::fill::first_price_ts_ns;
use crate::periods::{has_coins_and_shares, period_starts, sets_calendar};
use crate::replay::{
    ReplayConfig, ReplayResult, ReturnMoments, TRADING_DAYS_PER_YEAR, return_moments,
    run_replay_after,
};
use crate::stats::deflated_sharpe;
use crate::strategy::Strategy;
use crate::toml_strategy::TomlStrategySpec;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ops::Range;
use stockwise_types::{InstrumentId, MarketEvent};

/// Maximum number of CPCV splits evaluated in a single call to bound combinatorial runtime.
pub const MAX_CPCV_SPLITS: usize = 1_000;

/// Contiguous time groups used by [`run_cpcv`] (`C(8, 4) = 70` splits).
pub(crate) const CPCV_GROUPS: usize = 8;

/// Fewest periods per group for [`run_cpcv`]; shorter groups give meaningless Sharpe ratios.
pub(crate) const MIN_CPCV_GROUP_PERIODS: usize = 10;

/// Fewest bars before the first day for a strategy that needs any.
const MIN_LEAD_BARS: usize = 250;

/// Fewer days than this are not worth a test of their own.
const MIN_TESTED_PERIODS: usize = 5;

/// Single rolling train/test index split for walk-forward evaluation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitRange {
    /// In-sample training bar slice.
    pub train: Range<usize>,
    /// Out-of-sample test bar slice.
    pub test: Range<usize>,
}

/// Metrics for one completed walk-forward fold.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WalkForwardFold {
    /// Zero-based fold index.
    pub fold: usize,
    /// In-sample training slice.
    pub train: Range<usize>,
    /// Out-of-sample testing slice.
    pub test: Range<usize>,
    /// Replay result on the training window.
    pub in_sample: ReplayResult,
    /// Replay result on the unseen test window.
    pub out_of_sample: ReplayResult,
}

/// Aggregated walk-forward validation report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WalkForwardReport {
    /// Per-fold IS and OOS replay results.
    pub folds: Vec<WalkForwardFold>,
    /// Mean in-sample return across folds (percent).
    pub avg_is_return_pct: f64,
    /// Mean out-of-sample return across folds (percent).
    pub avg_oos_return_pct: f64,
    /// Mean in-sample Sharpe ratio across folds with defined Sharpe.
    pub avg_is_sharpe: Option<f64>,
    /// Mean out-of-sample Sharpe ratio across folds with defined Sharpe.
    pub avg_oos_sharpe: Option<f64>,
}

/// Generate deterministic rolling walk-forward train/test splits.
#[must_use]
pub fn walk_forward_splits(
    n_bars: usize,
    train_len: usize,
    test_len: usize,
    step: usize,
) -> Vec<SplitRange> {
    let Some(window_len) = train_len.checked_add(test_len) else {
        return Vec::new();
    };
    if train_len == 0 || test_len == 0 || step == 0 || window_len > n_bars {
        return Vec::new();
    }
    let mut splits = Vec::new();
    let mut train_start = 0usize;
    while let Some(test_end) = train_start.checked_add(window_len)
        && test_end <= n_bars
    {
        let train_end = train_start + train_len;
        splits.push(SplitRange {
            train: train_start..train_end,
            test: train_end..test_end,
        });
        let Some(next_start) = train_start.checked_add(step) else {
            break;
        };
        train_start = next_start;
    }
    splits
}

/// Bars to show a strategy before its first day when it needs `warmup` for a first signal. RSI and ATR
/// settle over several times their period, so it is more than that. A strategy that needs none can buy
/// on its first day, and what the size of that order costs depends on the days before.
#[must_use]
pub fn lead_bars(warmup: usize) -> usize {
    if warmup == 0 {
        // Twice as many, because a share does not trade on every day of a basket.
        2 * crate::volume::WINDOW
    } else {
        warmup.saturating_mul(4).max(MIN_LEAD_BARS)
    }
}

/// Divide `events`, sorted by time, into those that only warm a strategy up and those that are tested.
///
/// The test starts at the first price from `from_ns` on. Without it, the first [`lead_bars`] of the
/// symbol that has them soonest (of the shares, when coins are tested with them) warm the strategy up, or just `warmup` when that would take half of the
/// history, or none when hardly anything would be left or `warmup` is 0. At most [`lead_bars`] days are
/// used either way, so naming the first tested day repeats a test, except one without a `warmup`.
#[must_use]
pub fn split_warmup(
    mut events: Vec<MarketEvent>,
    from_ns: Option<i64>,
    warmup: usize,
) -> (Vec<MarketEvent>, Vec<MarketEvent>) {
    let lead = lead_bars(warmup);
    let start = from_ns.or_else(|| {
        if warmup == 0 {
            return None;
        }
        let first = if period_count(&events) > lead.saturating_mul(2) {
            lead
        } else {
            warmup
        };
        let mut seen: BTreeMap<&InstrumentId, usize> = BTreeMap::new();
        // A coin has more bars than a share, and would begin the test before the share is ready.
        let both = has_coins_and_shares(events.iter().map(MarketEvent::instrument));
        let first_ready = events.iter().position(|event| {
            if !sets_calendar(event, both) {
                return false;
            }
            let bars = seen.entry(event.instrument()).or_default();
            *bars += 1;
            *bars > first
        })?;
        let left = period_count(&events[first_ready..]);
        (left >= MIN_TESTED_PERIODS).then(|| first_price_ts_ns(&events[first_ready]))
    });
    let Some(start) = start else {
        return (Vec::new(), events);
    };
    // A bar that is still open when the test starts would tell the strategy a price from the future, so
    // it belongs to neither side. The events are sorted by their end, which says nothing about openings.
    let opens = |event: &MarketEvent| first_price_ts_ns(event);
    let start = events.iter().map(opens).filter(|&ns| ns >= start).min();
    let start = start.unwrap_or(i64::MAX);
    let tested = events
        .iter()
        .filter(|e| opens(e) >= start)
        .cloned()
        .collect();
    events.retain(|e| opens(e) < start && e.ts_ns() <= start);
    let days = period_starts(&events);
    if let Some(&unused) = days.len().checked_sub(lead).and_then(|n| days.get(n)) {
        events.drain(..unused);
    }
    (events, tested)
}

/// How many periods `events` have: days for daily bars, whatever the number of symbols. With coins and shares
/// together, the days on which shares traded.
#[must_use]
pub fn period_count(events: &[MarketEvent]) -> usize {
    period_starts(events).len()
}

/// Symbols of `tested` with fewer than `warmup` bars in `earlier`, and how many they have. Their
/// first signals can come late.
#[must_use]
pub fn cold_symbols(
    earlier: &[MarketEvent],
    tested: &[MarketEvent],
    warmup: usize,
) -> Vec<(InstrumentId, usize)> {
    let mut bars: BTreeMap<&InstrumentId, usize> =
        tested.iter().map(|e| (e.instrument(), 0)).collect();
    for event in earlier {
        if let Some(count) = bars.get_mut(event.instrument()) {
            *count += 1;
        }
    }
    bars.into_iter()
        .filter(|(_, count)| *count < warmup)
        .map(|(id, count)| (id.clone(), count))
        .collect()
}

/// Execute walk-forward validation across `events` after the first `warmup_events`.
///
/// Lengths count timestamps, so the bars of one day stay together. `make_strategy` gets all events
/// before a window and returns a strategy that is ready to trade on its first day. The ranges in the
/// report count the tested events only.
pub fn run_walk_forward<F>(
    events: &[MarketEvent],
    warmup_events: usize,
    train_len: usize,
    test_len: usize,
    step: usize,
    cfg: &ReplayConfig,
    mut make_strategy: F,
) -> Result<WalkForwardReport, EngineError>
where
    F: FnMut(&[MarketEvent]) -> Result<Box<dyn Strategy>, EngineError>,
{
    let tested = &events[warmup_events..];
    let mut starts = period_starts(tested);
    let splits = walk_forward_splits(starts.len(), train_len, test_len, step);
    starts.push(tested.len());
    let in_events = |r: Range<usize>| starts[r.start]..starts[r.end];
    let mut folds = Vec::with_capacity(splits.len());
    let mut is_returns = Vec::with_capacity(splits.len());
    let mut oos_returns = Vec::with_capacity(splits.len());
    let mut is_sharpes = Vec::new();
    let mut oos_sharpes = Vec::new();

    for (idx, split) in splits.into_iter().enumerate() {
        let split = SplitRange {
            train: in_events(split.train),
            test: in_events(split.test),
        };
        let mut replay = |window: &Range<usize>| {
            let earlier = &events[..warmup_events + window.start];
            let mut strategy = make_strategy(earlier)?;
            run_replay_after(strategy.as_mut(), earlier, &tested[window.clone()], cfg)
        };
        let in_sample = replay(&split.train)?;
        let out_of_sample = replay(&split.test)?;

        is_returns.push(in_sample.total_return_pct);
        oos_returns.push(out_of_sample.total_return_pct);
        if let Some(s) = in_sample.sharpe {
            is_sharpes.push(s);
        }
        if let Some(s) = out_of_sample.sharpe {
            oos_sharpes.push(s);
        }
        folds.push(WalkForwardFold {
            fold: idx,
            train: split.train,
            test: split.test,
            in_sample,
            out_of_sample,
        });
    }

    let mean = |xs: &[f64]| {
        if xs.is_empty() {
            0.0
        } else {
            xs.iter().sum::<f64>() / xs.len() as f64
        }
    };
    let opt_mean = |xs: &[f64]| (!xs.is_empty()).then(|| mean(xs));

    Ok(WalkForwardReport {
        folds,
        avg_is_return_pct: mean(&is_returns),
        avg_oos_return_pct: mean(&oos_returns),
        avg_is_sharpe: opt_mean(&is_sharpes),
        avg_oos_sharpe: opt_mean(&oos_sharpes),
    })
}

/// Combinatorially Purged Cross-Validation (CPCV) & Probability of Backtest Overfitting summary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PboResult {
    /// Probability of backtest overfitting in `[0.0, 1.0]`.
    pub pbo: f64,
    /// Number of combinatorial splits evaluated (`C(n_groups, n_groups / 2)`).
    pub n_splits: usize,
    /// Number of contiguous time groups.
    pub n_groups: usize,
    /// Number of candidate strategy return series.
    pub n_trials: usize,
    /// Relative-rank logits `ln(omega / (1 - omega))` per split (`<= 0` means below median OOS).
    pub logits: Vec<f64>,
    /// Out-of-sample annualized Sharpe ratio of the IS winner for each split.
    pub oos_sharpes: Vec<f64>,
    /// Median OOS Sharpe ratio across all splits.
    pub median_oos_sharpe: f64,
}

/// Binomial coefficient `C(n, k)` (saturating at `usize::MAX`).
fn binomial(n: usize, k: usize) -> usize {
    if k > n {
        return 0;
    }
    let k = k.min(n - k);
    let mut c: u128 = 1;
    for i in 0..k {
        c = c.saturating_mul((n - i) as u128) / (i + 1) as u128;
        if c > usize::MAX as u128 {
            return usize::MAX;
        }
    }
    c as usize
}

/// Lexicographic generation of all `k`-subsets of `0..n`.
pub(crate) fn combinations(n: usize, k: usize) -> Vec<Vec<usize>> {
    let mut out = Vec::new();
    if k == 0 || k > n {
        return out;
    }
    let mut c: Vec<usize> = (0..k).collect();
    loop {
        out.push(c.clone());
        let Some(i) = (0..k).rev().find(|&i| c[i] != i + n - k) else {
            return out;
        };
        c[i] += 1;
        for j in i + 1..k {
            c[j] = c[j - 1] + 1;
        }
    }
}

/// Cut `0..len` into `n` contiguous groups whose lengths differ by at most one.
pub(crate) fn group_ranges(len: usize, n: usize) -> Vec<Range<usize>> {
    let (size, extra) = (len / n, len % n);
    let mut start = 0usize;
    (0..n)
        .map(|g| {
            let end = start + size + usize::from(g < extra);
            let r = start..end;
            start = end;
            r
        })
        .collect()
}

fn runs(mask: &[bool]) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut start = None;
    for (i, &k) in mask.iter().chain(std::iter::once(&false)).enumerate() {
        match (k, start) {
            (true, None) => start = Some(i),
            (false, Some(s)) => {
                out.push(s..i);
                start = None;
            }
            _ => {}
        }
    }
    out
}

pub(crate) fn train_ranges(
    groups: &[Range<usize>],
    test: &[usize],
    purge: usize,
    embargo: usize,
) -> Vec<Range<usize>> {
    let Some(last) = groups.last() else {
        return Vec::new();
    };
    let hi = last.end;
    let mut keep = vec![true; hi];
    for &g in test {
        let r = &groups[g];
        let purged = r.start.saturating_sub(purge)..r.start;
        let embargoed = r.end..r.end.saturating_add(embargo).min(hi);
        for i in r.clone().chain(purged).chain(embargoed) {
            keep[i] = false;
        }
    }
    runs(&keep)
}

pub(crate) fn test_ranges(groups: &[Range<usize>], test: &[usize]) -> Vec<Range<usize>> {
    let mut out: Vec<Range<usize>> = Vec::new();
    for &g in test {
        let r = groups[g].clone();
        match out.last_mut() {
            Some(prev) if prev.end == r.start => prev.end = r.end,
            _ => out.push(r),
        }
    }
    out
}

pub(crate) fn sharpe_over(r: &[f64], ranges: &[Range<usize>]) -> f64 {
    let n: usize = ranges.iter().map(Range::len).sum();
    if n < 2 {
        return 0.0;
    }
    let values = || ranges.iter().flat_map(|g| r[g.clone()].iter().copied());
    let mean = values().sum::<f64>() / n as f64;
    let var = values().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1) as f64;
    if var.is_finite() && var > 0.0 {
        mean / var.sqrt() * TRADING_DAYS_PER_YEAR.sqrt()
    } else {
        0.0
    }
}

/// Average-tie rank in `1..=values.len()` (`1` = lowest).
pub(crate) fn average_rank(values: &[f64], idx: usize) -> f64 {
    let v = values[idx];
    let below = values.iter().filter(|x| **x < v).count();
    let tied = values.iter().filter(|x| **x == v).count().saturating_sub(1);
    1.0 + below as f64 + tied as f64 / 2.0
}

/// Compute CSCV/CPCV Probability of Backtest Overfitting (PBO) with zero purge/embargo.
#[must_use]
pub fn cpcv_pbo(trial_returns: &[Vec<f64>], n_groups: usize) -> Option<PboResult> {
    cpcv_pbo_purged(trial_returns, n_groups, 0, 0)
}

/// Compute Combinatorially Purged Cross-Validation (CPCV) PBO with explicit `purge` and `embargo` bars.
#[must_use]
pub fn cpcv_pbo_purged(
    trial_returns: &[Vec<f64>],
    n_groups: usize,
    purge: usize,
    embargo: usize,
) -> Option<PboResult> {
    let n_trials = trial_returns.len();
    if n_trials < 2 || n_groups < 2 || !n_groups.is_multiple_of(2) {
        return None;
    }
    let t = trial_returns[0].len();
    if t < n_groups
        || trial_returns
            .iter()
            .any(|s| s.len() != t || s.iter().any(|x| !x.is_finite()))
    {
        return None;
    }
    let test_groups = n_groups / 2;
    let total_splits = binomial(n_groups, test_groups);
    if total_splits == 0 || total_splits > MAX_CPCV_SPLITS {
        return None;
    }

    let groups = group_ranges(t, n_groups);
    let splits = combinations(n_groups, test_groups);
    let mut logits = Vec::with_capacity(splits.len());
    let mut oos_sharpes = Vec::with_capacity(splits.len());
    let mut underperform = 0usize;

    for test in &splits {
        let tr = train_ranges(&groups, test, purge, embargo);
        let te = test_ranges(&groups, test);
        if tr.is_empty() || te.is_empty() {
            continue;
        }
        let is_sr: Vec<f64> = trial_returns.iter().map(|s| sharpe_over(s, &tr)).collect();
        let oos_sr: Vec<f64> = trial_returns.iter().map(|s| sharpe_over(s, &te)).collect();

        // Deterministic argmax (lowest index breaks exact ties).
        let mut best = 0usize;
        for (i, &sr) in is_sr.iter().enumerate().skip(1) {
            if sr > is_sr[best] {
                best = i;
            }
        }
        let rank = average_rank(&oos_sr, best);
        let omega = (rank / (n_trials as f64 + 1.0)).clamp(1e-12, 1.0 - 1e-12);
        let logit = (omega / (1.0 - omega)).ln();
        if logit <= 0.0 {
            underperform += 1;
        }
        logits.push(logit);
        oos_sharpes.push(oos_sr[best]);
    }

    let n_splits = logits.len();
    if n_splits == 0 {
        return None;
    }
    let mut sorted_oos = oos_sharpes.clone();
    sorted_oos.sort_by(f64::total_cmp);
    let median_oos_sharpe = percentile_sorted(&sorted_oos, 0.5);
    let pbo = (underperform as f64 / n_splits as f64).clamp(0.0, 1.0);

    Some(PboResult {
        pbo,
        n_splits,
        n_groups,
        n_trials,
        logits,
        oos_sharpes,
        median_oos_sharpe,
    })
}

/// Result of one parameter set evaluated by [`run_cpcv`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CpcvTrial {
    /// Effective parameters, e.g. `"fast=10 slow=30"`.
    pub params: String,
    /// Total return over the whole replay (percent).
    pub total_return_pct: f64,
    /// Annualised Sharpe ratio after the shared warm-up (`0.0` when the set never traded).
    pub sharpe: f64,
    /// Number of fills.
    pub fills: usize,
}

/// CPCV report over a strategy's parameter neighbourhood.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CpcvReport {
    /// Parameter sets tried; the requested strategy comes first.
    pub trials: Vec<CpcvTrial>,
    /// Parameters of the trial with the highest Sharpe ratio.
    pub best_params: String,
    /// Deflated Sharpe Ratio of the best trial, corrected for `trials.len()` attempts.
    pub best_dsr: Option<f64>,
    /// Periods evaluated after dropping the longest warm-up.
    pub periods: usize,
    /// Periods dropped from training before each test group.
    pub purge: usize,
    /// Periods dropped from training after each test group.
    pub embargo: usize,
    /// Probability of backtest overfitting across all splits.
    pub pbo: PboResult,
    /// What was tested in another way than the strategy itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// A set that stopped early would stand still in all later periods, which says nothing about its numbers.
const WITHOUT_LIMIT: &str = "the parameter sets were tested without max_drawdown_pct, because one that stops early trades in no later period";

/// Replay every parameter set around `spec` over `events` and cross-validate picking the best one. The
/// `earlier` events only get the indicators ready, as for the run itself; what they are too few for is
/// left out of the comparison.
///
/// Fails when there is too little history, or when fewer than two parameter sets have distinct
/// returns after the warm-up: all trials would tie, and tied ranks read as certain overfitting.
pub fn run_cpcv(
    spec: &TomlStrategySpec,
    earlier: &[MarketEvent],
    events: &[MarketEvent],
    cfg: &ReplayConfig,
) -> Result<CpcvReport, EngineError> {
    run_cpcv_all(std::slice::from_ref(spec), earlier, events, cfg)
}

/// [`run_cpcv`] over the parameter sets around all of `strategies`, as one choice among all of them. With
/// several strategies each set is called by the name of its strategy, such as `"breakout: lookback=20"`.
pub fn run_cpcv_all(
    strategies: &[TomlStrategySpec],
    earlier: &[MarketEvent],
    events: &[MarketEvent],
    cfg: &ReplayConfig,
) -> Result<CpcvReport, EngineError> {
    let limited = strategies.iter().any(|s| s.max_drawdown_pct.is_some());
    let specs: Vec<TomlStrategySpec> = strategies
        .iter()
        .map(|strategy| TomlStrategySpec {
            max_drawdown_pct: None,
            ..strategy.clone()
        })
        .flat_map(|strategy| strategy.parameter_neighbourhood())
        .collect();
    let warmup = specs
        .iter()
        .map(TomlStrategySpec::warmup_bars)
        .max()
        .unwrap_or(0)
        .saturating_sub(period_count(earlier));

    let yearly = bars_per_year(events).sqrt();
    let mut trials = Vec::with_capacity(specs.len());
    let mut moments = Vec::with_capacity(specs.len());
    let mut returns = Vec::with_capacity(specs.len());
    for variant in specs {
        let params = match strategies {
            [_] => variant.params_label(),
            _ => format!("{}: {}", variant.name, variant.params_label()),
        };
        let result = run_replay_after(
            variant.build_warm(earlier, cfg.initial_cash)?.as_mut(),
            earlier,
            events,
            &variant.config(cfg)?,
        )?;
        let all = result.period_returns();
        let needed = warmup + CPCV_GROUPS * MIN_CPCV_GROUP_PERIODS;
        if all.len() < needed {
            return Err(EngineError::InvalidParameter {
                name: "cpcv",
                detail: format!(
                    "needs at least {needed} periods ({warmup} warm-up + {CPCV_GROUPS} groups of \
                     {MIN_CPCV_GROUP_PERIODS}), got {}",
                    all.len()
                ),
            });
        }
        let series = all[warmup..].to_vec();
        let m = return_moments(&series);
        trials.push(CpcvTrial {
            params,
            total_return_pct: result.total_return_pct,
            sharpe: m.as_ref().map_or(0.0, |m| m.sharpe) * yearly,
            fills: result.fills.len(),
        });
        moments.push(m);
        returns.push(series);
    }

    // Fills alone are not enough: a set can finish trading inside the warm-up.
    // Identical series tie in every split, however much they moved.
    let mut distinct: Vec<&Vec<f64>> = Vec::new();
    for (series, m) in returns.iter().zip(&moments) {
        if m.is_some() && !distinct.contains(&series) {
            distinct.push(series);
        }
    }
    if distinct.len() < 2 {
        return Err(EngineError::InvalidParameter {
            name: "cpcv",
            detail: format!(
                "only {} of {} parameter sets had distinct returns after the warm-up, so there is \
                 nothing to compare; use more history, or check that the risk limits allow the \
                 order size",
                distinct.len(),
                trials.len()
            ),
        });
    }

    let periods = returns[0].len();
    // 1% of the sample either side of each test group.
    let gap = periods.div_ceil(100);
    let mut pbo = cpcv_pbo_purged(&returns, CPCV_GROUPS, gap, gap).ok_or_else(|| {
        EngineError::InvalidParameter {
            name: "cpcv",
            detail: "return series could not be cross-validated".into(),
        }
    })?;

    // They are worked out as if each period were a day.
    let factor = yearly / TRADING_DAYS_PER_YEAR.sqrt();
    if factor != 1.0 {
        pbo.oos_sharpes.iter_mut().for_each(|s| *s *= factor);
        pbo.median_oos_sharpe *= factor;
    }

    let best = best_of_moments(&moments, periods);
    Ok(CpcvReport {
        best_params: trials[best.index].params.clone(),
        best_dsr: best.deflated_sharpe,
        periods,
        purge: gap,
        embargo: gap,
        pbo,
        trials,
        note: limited.then(|| WITHOUT_LIMIT.into()),
    })
}

/// The highest Sharpe ratio among several tries.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct BestOf {
    /// Which one it is.
    pub index: usize,
    /// How many were tried.
    pub tries: usize,
    /// Its Deflated Sharpe Ratio, corrected for `tries`: the chance that it is better than the luckiest
    /// of so many tries without skill.
    pub deflated_sharpe: Option<f64>,
}

/// Find the highest Sharpe ratio among `returns`, one series of the same length for each strategy tried.
/// `None` when none of them has any variation.
#[must_use]
pub fn best_of(returns: &[Vec<f64>]) -> Option<BestOf> {
    let moments: Vec<_> = returns.iter().map(|r| return_moments(r)).collect();
    let periods = returns.first()?.len();
    let any = moments.iter().any(Option::is_some);
    any.then(|| best_of_moments(&moments, periods))
}

fn best_of_moments(moments: &[Option<ReturnMoments>], periods: usize) -> BestOf {
    // Deflated Sharpe works on per-period ratios. A set that never traded still counts as a try.
    let ratios: Vec<f64> = moments
        .iter()
        .map(|m| m.as_ref().map_or(0.0, |m| m.sharpe))
        .collect();
    // It cannot be the best one though, even when every set that traded lost money.
    let index = (0..ratios.len())
        .filter(|&i| moments[i].is_some())
        .reduce(|b, i| if ratios[i] > ratios[b] { i } else { b })
        .unwrap_or(0);
    let mean = ratios.iter().sum::<f64>() / ratios.len() as f64;
    let spread = (ratios.iter().map(|s| (s - mean).powi(2)).sum::<f64>()
        / (ratios.len().max(2) - 1) as f64)
        .sqrt();
    let deflated_sharpe = moments[index]
        .as_ref()
        .and_then(|m| deflated_sharpe(m.sharpe, spread, ratios.len(), periods, m.skew, m.kurt));
    BestOf {
        index,
        tries: ratios.len(),
        deflated_sharpe,
    }
}

/// What came of choosing the strategy with the highest Sharpe ratio in each train window.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WalkForwardChoice {
    /// The strategy chosen in each fold, by its place in the list.
    pub chosen: Vec<usize>,
    /// Mean return of the chosen ones on the test windows that followed (percent).
    pub avg_oos_return_pct: f64,
}

/// Choose among strategies as a person would who sees only the train windows. `reports` are over the
/// same folds. One that did not trade in a train window counts with a Sharpe ratio of 0.
#[must_use]
pub fn walk_forward_choice(reports: &[&WalkForwardReport]) -> Option<WalkForwardChoice> {
    let folds = reports.iter().map(|r| r.folds.len()).min()?;
    let sharpe = |i: usize, fold: usize| reports[i].folds[fold].in_sample.sharpe.unwrap_or(0.0);
    let chosen: Vec<usize> = (0..folds)
        .map(|fold| {
            let all = 1..reports.len();
            all.fold(0, |b, i| {
                if sharpe(i, fold) > sharpe(b, fold) {
                    i
                } else {
                    b
                }
            })
        })
        .collect();
    let returns = chosen.iter().zip(0..);
    let sum: f64 = returns
        .map(|(&i, fold): (_, usize)| reports[i].folds[fold].out_of_sample.total_return_pct)
        .sum();
    (folds > 0).then_some(WalkForwardChoice {
        avg_oos_return_pct: sum / folds as f64,
        chosen,
    })
}

/// Deterministic bootstrap Monte Carlo summary percentiles.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MonteCarloSummary {
    /// Number of bootstrap paths simulated.
    pub iterations: usize,
    /// Seed used for the SplitMix64 PRNG.
    pub seed: u64,
    /// 5th percentile cumulative terminal return (percent).
    pub return_p5_pct: f64,
    /// 50th percentile (median) cumulative terminal return (percent).
    pub return_p50_pct: f64,
    /// 95th percentile cumulative terminal return (percent).
    pub return_p95_pct: f64,
    /// 5th percentile maximum drawdown (percent, non-negative).
    pub max_drawdown_p5_pct: f64,
    /// 50th percentile (median) maximum drawdown (percent, non-negative).
    pub max_drawdown_p50_pct: f64,
    /// 95th percentile maximum drawdown (percent, non-negative).
    pub max_drawdown_p95_pct: f64,
}

#[derive(Debug, Clone)]
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound
    }
}

pub(crate) fn percentile_sorted(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let idx = p.clamp(0.0, 1.0) * (sorted.len() - 1) as f64;
    let lo = idx.floor() as usize;
    let hi = idx.ceil() as usize;
    let frac = idx - lo as f64;
    sorted[lo] + frac * (sorted[hi] - sorted[lo])
}

/// Run deterministic bootstrap Monte Carlo resampling on period `returns`.
#[must_use]
pub fn monte_carlo_bootstrap(
    returns: &[f64],
    iterations: usize,
    seed: u64,
) -> Option<MonteCarloSummary> {
    if returns.is_empty() || iterations == 0 || returns.iter().any(|r| !r.is_finite()) {
        return None;
    }
    let mut rng = SplitMix64(seed);
    let n = returns.len();
    let mut total_returns = Vec::with_capacity(iterations);
    let mut max_drawdowns = Vec::with_capacity(iterations);

    for _ in 0..iterations {
        let mut eq = 1.0_f64;
        let mut peak = 1.0_f64;
        let mut max_dd = 0.0_f64;
        for _ in 0..n {
            let r = returns[rng.next_usize(n)];
            eq = (eq * (1.0 + r)).max(0.0);
            if eq > peak {
                peak = eq;
            }
            if peak > 0.0 {
                let dd = ((peak - eq) / peak * 100.0).clamp(0.0, 100.0);
                if dd > max_dd {
                    max_dd = dd;
                }
            }
        }
        total_returns.push((eq - 1.0) * 100.0);
        max_drawdowns.push(max_dd);
    }

    total_returns.sort_by(f64::total_cmp);
    max_drawdowns.sort_by(f64::total_cmp);

    Some(MonteCarloSummary {
        iterations,
        seed,
        return_p5_pct: percentile_sorted(&total_returns, 0.05),
        return_p50_pct: percentile_sorted(&total_returns, 0.50),
        return_p95_pct: percentile_sorted(&total_returns, 0.95),
        max_drawdown_p5_pct: percentile_sorted(&max_drawdowns, 0.05),
        max_drawdown_p50_pct: percentile_sorted(&max_drawdowns, 0.50),
        max_drawdown_p95_pct: percentile_sorted(&max_drawdowns, 0.95),
    })
}

/// How often each of several strategies ends with the highest return (percent of `iterations`), when the
/// same periods are drawn at random for all of them. Equal returns share the win. The draws are those
/// of [`monte_carlo_bootstrap`] with the same seed.
#[must_use]
pub fn bootstrap_wins(returns: &[Vec<f64>], iterations: usize, seed: u64) -> Option<Vec<f64>> {
    let n = returns.first()?.len();
    let usable = |r: &Vec<f64>| r.len() == n && r.iter().all(|x| x.is_finite());
    if n == 0 || iterations == 0 || !returns.iter().all(usable) {
        return None;
    }
    let mut rng = SplitMix64(seed);
    let mut wins = vec![0.0; returns.len()];
    for _ in 0..iterations {
        let mut ends = vec![1.0_f64; returns.len()];
        for _ in 0..n {
            let period = rng.next_usize(n);
            for (end, series) in ends.iter_mut().zip(returns) {
                *end = (*end * (1.0 + series[period])).max(0.0);
            }
        }
        let top = ends.iter().copied().fold(f64::MIN, f64::max);
        let first = ends.iter().filter(|end| **end == top).count() as f64;
        for (win, end) in wins.iter_mut().zip(&ends) {
            if *end == top {
                *win += 100.0 / first / iterations as f64;
            }
        }
    }
    Some(wins)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::costs::CostModel;
    use crate::replay::run_replay;
    use crate::strategies::SmaCrossStrategy;
    use crate::toml_strategy::resolve_strategy_spec;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use stockwise_types::{Bar, Currency, InstrumentId, Money, Price, Qty, RiskLimits};

    #[test]
    fn walk_forward_splits_and_runs_folds() {
        let splits = walk_forward_splits(30, 10, 5, 5);
        assert_eq!(splits.len(), 4);
        assert_eq!(splits[0].train, 0..10);
        assert_eq!(splits[0].test, 10..15);
        assert_eq!(splits[3].train, 15..25);
        assert_eq!(splits[3].test, 25..30);
        assert!(walk_forward_splits(10, 8, 5, 1).is_empty());

        let inst: InstrumentId = "ALPACA:MSFT".parse().unwrap();
        let events: Vec<MarketEvent> = (0..25)
            .map(|i| {
                let p = Decimal::from(100 + (i % 7));
                MarketEvent::Bar(Bar {
                    instrument: inst.clone(),
                    open_ts_ns: i,
                    close_ts_ns: i,
                    open: Price::try_new(p).unwrap(),
                    high: Price::try_new(p + dec!(1)).unwrap(),
                    low: Price::try_new(p - dec!(1)).unwrap(),
                    close: Price::try_new(p).unwrap(),
                    volume: dec!(100),
                })
            })
            .collect();
        let cfg = ReplayConfig {
            initial_cash: Money::new(dec!(50000), Currency::USD),
            cost_model: CostModel::us_zero(),
            risk_limits: RiskLimits {
                max_order_notional: dec!(25000),
                max_position_weight_pct: dec!(50),
                max_daily_loss: dec!(5000),
                kill_switch_armed: false,
            },
            allow_short: false,
            fill_timing: crate::sim::FillTiming::default(),
            fill_model: crate::FillModel::Fixed,
            dividends: Default::default(),
        };
        let report = run_walk_forward(&events, 0, 10, 5, 5, &cfg, |_| {
            let strategy = SmaCrossStrategy::new("wf-sma", 2, 4, Qty::new(dec!(5)));
            Ok(Box::new(strategy))
        })
        .unwrap();
        assert_eq!(report.folds.len(), 3);

        // Checked arithmetic prevents overflow when step == usize::MAX or train_len + test_len overflows.
        let single = walk_forward_splits(30, 10, 5, usize::MAX);
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].train, 0..10);
        assert_eq!(single[0].test, 10..15);
        assert!(walk_forward_splits(usize::MAX, usize::MAX, 1, 1).is_empty());
    }

    #[test]
    fn cpcv_pbo_distinguishes_consistent_edge_and_rejects_invalid_inputs() {
        assert_eq!(cpcv_pbo(&[vec![0.01; 20]], 4), None); // single trial
        assert_eq!(cpcv_pbo(&[vec![0.01; 20], vec![0.0; 20]], 3), None); // odd groups

        // Trial 0 consistently outperforms Trial 1 & 2 across every group -> PBO = 0.0
        let good = (0..40)
            .map(|i| if i % 2 == 0 { 0.02 } else { 0.01 })
            .collect::<Vec<_>>();
        let flat = (0..40)
            .map(|i| if i % 2 == 0 { 0.001 } else { -0.001 })
            .collect::<Vec<_>>();
        let bad = (0..40)
            .map(|i| if i % 2 == 0 { -0.01 } else { -0.02 })
            .collect::<Vec<_>>();
        let res = cpcv_pbo(&[good, flat, bad], 4).unwrap();
        assert_eq!(res.n_splits, 6); // C(4, 2)
        assert_eq!(res.pbo, 0.0);
        assert!(res.median_oos_sharpe > 0.0);

        // Regime-flipping trials: winner in first half loses in second half -> high PBO
        let flip_a: Vec<f64> = (0..40)
            .map(|i| {
                let s = if i % 2 == 0 { 0.02 } else { 0.01 };
                if i < 20 { s } else { -s }
            })
            .collect();
        let flip_b: Vec<f64> = flip_a.iter().map(|x| -x).collect();
        let overfit = cpcv_pbo(&[flip_a, flip_b], 2).unwrap();
        assert_eq!(overfit.pbo, 1.0);
    }

    fn cpcv_cfg() -> ReplayConfig {
        ReplayConfig {
            initial_cash: Money::new(dec!(10000), Currency::USD),
            cost_model: CostModel::us_zero(),
            risk_limits: RiskLimits {
                max_order_notional: dec!(25000),
                max_position_weight_pct: dec!(100),
                max_daily_loss: dec!(5000),
                kill_switch_armed: false,
            },
            allow_short: false,
            fill_timing: crate::sim::FillTiming::default(),
            fill_model: crate::FillModel::Fixed,
            dividends: Default::default(),
        }
    }

    /// `n` daily bars per symbol, oscillating so moving averages keep crossing.
    fn wavy_events(symbols: &[&str], n: i64) -> Vec<MarketEvent> {
        const DAY_NS: i64 = 86_400_000_000_000;
        (0..n)
            .flat_map(|i| {
                symbols.iter().enumerate().map(move |(k, sym)| {
                    // A 56-bar triangle wave in whole cents, on a slow rise.
                    let phase = (i + 9 * k as i64) % 56;
                    let cents = 10_000 + ((phase - 28).abs() - 14) * 85 + i * 5;
                    let p = Decimal::new(cents, 2);
                    MarketEvent::Bar(Bar {
                        instrument: sym.parse().unwrap(),
                        open_ts_ns: i * DAY_NS,
                        close_ts_ns: i * DAY_NS,
                        open: Price::try_new(p).unwrap(),
                        high: Price::try_new(p + dec!(1)).unwrap(),
                        low: Price::try_new(p - dec!(1)).unwrap(),
                        close: Price::try_new(p).unwrap(),
                        volume: dec!(100),
                    })
                })
            })
            .collect()
    }

    #[test]
    fn run_cpcv_reports_every_trial_and_counts_periods_not_events() {
        let spec = resolve_strategy_spec("sma-cross", Qty::new(dec!(5))).unwrap();
        let one = run_cpcv(&spec, &[], &wavy_events(&["AAPL"], 300), &cpcv_cfg()).unwrap();
        assert_eq!(one.trials.len(), spec.parameter_neighbourhood().len());
        assert_eq!(one.trials[0].params, "fast=10 slow=30");
        assert_eq!(one.pbo.n_splits, 70);
        assert!((0.0..=1.0).contains(&one.pbo.pbo));
        assert!((0.0..=1.0).contains(&one.best_dsr.unwrap()));
        // 300 bars minus the longest warm-up (slow = 45).
        assert_eq!(one.periods, 255);
        assert_eq!((one.purge, one.embargo), (3, 3));
        let top = one.trials.iter().map(|t| t.sharpe).fold(f64::MIN, f64::max);
        let best = one.trials.iter().find(|t| t.params == one.best_params);
        assert_eq!(best.unwrap().sharpe, top);

        // Two symbols share timestamps, so the number of periods must not double.
        let two = run_cpcv(
            &spec,
            &[],
            &wavy_events(&["AAPL", "MSFT"], 300),
            &cpcv_cfg(),
        )
        .unwrap();
        assert_eq!(two.periods, 255);
    }

    #[test]
    fn headline_sharpe_of_two_symbols_uses_one_return_per_timestamp() {
        let spec = resolve_strategy_spec("sma-cross", Qty::new(dec!(5))).unwrap();
        let events = wavy_events(&["AAPL", "MSFT"], 300);
        let r = run_replay(spec.build().unwrap().as_mut(), &events, &cpcv_cfg()).unwrap();
        assert_eq!(r.equity_curve.len(), 300);
        let returns = r.period_returns();
        assert_eq!(returns.len(), 300);
        let want = return_moments(&returns).unwrap().sharpe * TRADING_DAYS_PER_YEAR.sqrt();
        assert_eq!(r.sharpe, Some(want));
    }

    /// 300 daily AAPL bars whose open, high, low and close are all `cents(i)`.
    fn flat_bars(cents: impl Fn(i64) -> i64) -> Vec<MarketEvent> {
        (0..300_i64)
            .map(|i| {
                let p = Price::try_new(Decimal::new(cents(i), 2)).unwrap();
                MarketEvent::Bar(Bar {
                    instrument: "AAPL".parse().unwrap(),
                    open_ts_ns: i * 86_400_000_000_000,
                    close_ts_ns: i * 86_400_000_000_000,
                    open: p,
                    high: p,
                    low: p,
                    close: p,
                    volume: dec!(100),
                })
            })
            .collect()
    }

    #[test]
    fn run_cpcv_refuses_identical_series_and_never_picks_an_idle_set() {
        let spec = resolve_strategy_spec("breakout", Qty::new(dec!(5))).unwrap();
        // Every lookback buys on the same bar after the warm-up and holds.
        let same = flat_bars(|i| {
            if i < 60 {
                10_000
            } else {
                11_000 + (i % 2) * 100 + (i - 60) * 10
            }
        });
        let err = run_cpcv(&spec, &[], &same, &cpcv_cfg()).unwrap_err();
        assert!(err.to_string().contains("only 1 of"), "{err}");

        // Lower peaks every 20 bars: short lookbacks buy each rally and lose, long ones never buy.
        let falling = flat_bars(|i| {
            let phase = i % 20;
            20_000 - i * 5 + if phase < 10 { phase } else { 20 - phase } * 90
        });
        let report = run_cpcv(&spec, &[], &falling, &cpcv_cfg()).unwrap();
        assert!(report.trials.iter().any(|t| t.fills == 0));
        assert!(report.trials.iter().all(|t| t.fills == 0 || t.sharpe < 0.0));
        let best = report
            .trials
            .iter()
            .find(|t| t.params == report.best_params);
        assert!(best.unwrap().fills > 0);
        assert!(report.best_dsr.is_some());
    }

    #[test]
    fn run_cpcv_deflates_the_best_sharpe_for_the_number_of_trials() {
        let spec = resolve_strategy_spec("sma-cross", Qty::new(dec!(5))).unwrap();
        let events = wavy_events(&["AAPL"], 300);
        let report = run_cpcv(&spec, &[], &events, &cpcv_cfg()).unwrap();
        let best = spec
            .parameter_neighbourhood()
            .into_iter()
            .find(|s| s.params_label() == report.best_params)
            .unwrap();
        let replay = run_replay(best.build().unwrap().as_mut(), &events, &cpcv_cfg()).unwrap();
        let r = &replay.period_returns()[45..];
        let m = return_moments(r).unwrap();
        let undeflated =
            crate::stats::probabilistic_sharpe(m.sharpe, 0.0, r.len(), m.skew, m.kurt).unwrap();
        assert!(report.best_dsr.unwrap() < undeflated);
    }

    #[test]
    fn cpcv_over_several_strategies_counts_the_settings_of_all_of_them() {
        let specs = ["sma-cross", "breakout", "rsi-reversion"]
            .map(|name| resolve_strategy_spec(name, Qty::new(dec!(5))).unwrap());
        let events = wavy_events(&["AAPL"], 300);
        let sets: usize = specs
            .iter()
            .map(|s| s.parameter_neighbourhood().len())
            .sum();
        let all = run_cpcv_all(&specs, &[], &events, &cpcv_cfg()).unwrap();
        assert_eq!((all.trials.len(), all.pbo.n_trials), (sets, sets));
        assert_eq!(all.trials[0].params, "sma-cross: fast=10 slow=30");
        assert!(
            all.trials
                .iter()
                .any(|t| t.params == "breakout: lookback=20")
        );

        // One strategy alone gives what it always gave.
        let alone = run_cpcv(&specs[0], &[], &events, &cpcv_cfg()).unwrap();
        assert_eq!(alone.trials[0].params, "fast=10 slow=30");
        let one = run_cpcv_all(&specs[..1], &[], &events, &cpcv_cfg()).unwrap();
        assert_eq!(one, alone);
    }

    #[test]
    fn every_strategy_tried_makes_the_best_one_less_sure() {
        let noise = |seed: u64, edge: f64| -> Vec<f64> {
            let mut rng = SplitMix64(seed);
            let draw = |_| (rng.next_usize(2_001) as f64 - 1_000.0) / 100_000.0 + edge;
            (0..500).map(draw).collect()
        };
        let good = noise(1, 0.001);
        let mut tried = vec![good.clone()];
        let mut sure = best_of(&tried).unwrap().deflated_sharpe.unwrap();
        assert!(sure > 0.9, "{sure}");
        for others in [2, 10] {
            tried.extend((0..others).map(|seed| noise(50 + others + seed, -0.000_2)));
            let best = best_of(&tried).unwrap();
            assert_eq!((best.index, best.tries), (0, tried.len()));
            let less = best.deflated_sharpe.unwrap();
            assert!(less < sure, "{less} is not below {sure}");
            sure = less;
        }
        // One that never traded counts as a try, but is not the best even when the other lost.
        let lost = noise(3, -0.002);
        let best = best_of(&[vec![0.0; 500], lost]).unwrap();
        assert_eq!((best.index, best.tries), (1, 2));
        assert_eq!(best_of(&[vec![0.0; 500]]), None);
        assert_eq!(best_of(&[]), None);
    }

    #[test]
    fn walk_forward_chooses_by_the_train_window_only() {
        let report = |folds: &[(Option<f64>, f64)]| {
            let spec = resolve_strategy_spec("breakout", Qty::new(dec!(5))).unwrap();
            let mut strategy = spec.build().unwrap();
            let events = wavy_events(&["AAPL"], 30);
            let any = run_replay(strategy.as_mut(), &events, &cpcv_cfg()).unwrap();
            let folds = folds.iter().enumerate().map(|(fold, (sharpe, later))| {
                let (mut in_sample, mut out_of_sample) = (any.clone(), any.clone());
                in_sample.sharpe = *sharpe;
                out_of_sample.total_return_pct = *later;
                WalkForwardFold {
                    fold,
                    train: 0..1,
                    test: 1..2,
                    in_sample,
                    out_of_sample,
                }
            });
            WalkForwardReport {
                folds: folds.collect(),
                avg_is_return_pct: 0.0,
                avg_oos_return_pct: 0.0,
                avg_is_sharpe: None,
                avg_oos_sharpe: None,
            }
        };
        let a = report(&[(Some(1.0), -4.0), (Some(0.5), 3.0), (Some(-1.0), 9.0)]);
        let b = report(&[(Some(0.9), 10.0), (Some(2.0), 1.0), (None, 0.0)]);
        let choice = walk_forward_choice(&[&a, &b]).unwrap();
        assert_eq!(choice.chosen, [0, 1, 1]);
        assert_eq!(choice.avg_oos_return_pct, -1.0);
        assert_eq!(walk_forward_choice(&[]), None);
        assert_eq!(walk_forward_choice(&[&report(&[])]), None);
    }

    #[test]
    fn redrawn_periods_are_the_same_for_every_strategy() {
        let ups = vec![0.02, -0.01, 0.03, -0.02, 0.01];
        // Always a little better in the same periods, so it wins every time.
        let better: Vec<f64> = ups.iter().map(|r| r + 0.001).collect();
        let wins = bootstrap_wins(&[ups.clone(), better], 200, 42).unwrap();
        assert!(wins[0] == 0.0 && (wins[1] - 100.0).abs() < 1e-9, "{wins:?}");
        let even = bootstrap_wins(&[ups.clone(), ups.clone()], 200, 42).unwrap();
        assert!(even.iter().all(|w| (w - 50.0).abs() < 1e-9), "{even:?}");
        assert_eq!(bootstrap_wins(&[ups.clone(), vec![0.1]], 200, 42), None);
        assert_eq!(bootstrap_wins(&[], 200, 42), None);
        assert_eq!(bootstrap_wins(&[ups], 0, 42), None);
    }

    #[test]
    fn run_cpcv_refuses_short_history_and_trials_that_never_trade() {
        let spec = resolve_strategy_spec("sma-cross", Qty::new(dec!(5))).unwrap();
        let short = run_cpcv(&spec, &[], &wavy_events(&["AAPL"], 124), &cpcv_cfg());
        assert!(matches!(
            short,
            Err(EngineError::InvalidParameter { name: "cpcv", .. })
        ));

        // Every order breaks the notional cap: all trials tie, which would read as PBO = 1.0.
        let mut blocked = cpcv_cfg();
        blocked.risk_limits.max_order_notional = dec!(1);
        let err = run_cpcv(&spec, &[], &wavy_events(&["AAPL"], 300), &blocked).unwrap_err();
        assert!(err.to_string().contains("only 0 of"), "{err}");

        // One price step inside the warm-up: some sets buy, but nothing moves afterwards.
        let step = flat_bars(|i| if i < 20 { 10_000 } else { 11_000 });
        let breakout = resolve_strategy_spec("breakout", Qty::new(dec!(5))).unwrap();
        let bought = run_replay(breakout.build().unwrap().as_mut(), &step, &cpcv_cfg()).unwrap();
        assert_eq!(bought.fills.len(), 1);
        let spec = resolve_strategy_spec("breakout", Qty::new(dec!(5))).unwrap();
        let err = run_cpcv(&spec, &[], &step, &cpcv_cfg()).unwrap_err();
        assert!(err.to_string().contains("only 0 of"), "{err}");
    }

    #[test]
    fn monte_carlo_bootstrap_is_reproducible_and_ordered() {
        let returns = [0.01, -0.005, 0.02, -0.01, 0.005, 0.015, -0.008, 0.012];
        let a = monte_carlo_bootstrap(&returns, 500, 42).unwrap();
        let b = monte_carlo_bootstrap(&returns, 500, 42).unwrap();
        assert_eq!(a, b);
        assert!(a.return_p5_pct <= a.return_p50_pct);
        assert!(a.return_p50_pct <= a.return_p95_pct);
        assert!(a.max_drawdown_p5_pct <= a.max_drawdown_p50_pct);
        assert!(a.max_drawdown_p50_pct <= a.max_drawdown_p95_pct);

        let c = monte_carlo_bootstrap(&returns, 500, 99).unwrap();
        assert_ne!(a.return_p50_pct, c.return_p50_pct);
        assert_eq!(monte_carlo_bootstrap(&[], 10, 1), None);
        assert_eq!(monte_carlo_bootstrap(&returns, 0, 1), None);
    }

    /// A set that stopped early would stand still in all later periods, which says nothing about its numbers.
    #[test]
    fn cpcv_compares_the_settings_without_a_limit_on_losses() {
        let spec = resolve_strategy_spec("sma-cross", Qty::new(dec!(20))).unwrap();
        let limited = TomlStrategySpec {
            max_drawdown_pct: Some("0.5".into()),
            ..spec.clone()
        };
        let events = wavy_events(&["AAPL"], 400);
        let [free, stopped] =
            [&spec, &limited].map(|s| run_cpcv(s, &[], &events, &cpcv_cfg()).unwrap());
        assert_eq!(free.note, None);
        assert!(stopped.note.unwrap().contains("max_drawdown_pct"));
        assert_eq!(
            serde_json::to_value(&free.trials).unwrap(),
            serde_json::to_value(&stopped.trials).unwrap()
        );
        assert_eq!(free.pbo.pbo, stopped.pbo.pbo);
    }
}
