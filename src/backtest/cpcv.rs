//! Combinatorially Purged Cross-Validation (CPCV) and the Probability of
//! Backtest Overfitting (PBO): how much of a tuned strategy's edge survives
//! on data its parameters were not chosen on.
//!
//! History after the strategy's warm-up is cut into `N` contiguous groups of
//! bars. Each choice of `k` groups is one split: those `k` groups are its
//! test set and the rest its train set, so there are C(N, k) splits. Every
//! parameter set of the strategy's `[grid]` is simulated once over the whole
//! history, after costs. A split scores each parameter set by the Sharpe
//! ratio of its daily returns on the train bars and on the test bars; the
//! best on the train bars is the split's choice, and its test-bar Sharpe
//! ratio is out of sample.
//!
//! - **Purge.** The `purge` train bars just before each test group are
//!   dropped: a position opened there is still open inside the test group.
//! - **Embargo.** The `embargo` train bars just after each test group are
//!   dropped: their returns still depend on positions and indicator values
//!   from the test group.
//! - **Paths.** Each group is in the test set of C(N−1, k−1) splits. Taking
//!   the j-th of those splits for every group gives φ = k/N · C(N, k)
//!   complete out-of-sample paths through the history, each traded with
//!   parameters chosen without seeing that stretch. Their Sharpe ratios are a
//!   distribution rather than one number.
//! - **PBO** is the share of splits in which the train-set winner ranks in
//!   the bottom half of all parameter sets on the test set (logit ≤ 0).
//!
//! A parameter set with no variation in its returns over a set of bars (it
//! never traded there) scores a Sharpe ratio of 0, as in [`super::stats`].
//!
//! References:
//! - M. López de Prado, *Advances in Financial Machine Learning*, Wiley,
//!   2018: ch. 7 (purging and embargo) and ch. 12 (CPCV, φ[N, k]).
//! - D. H. Bailey, J. M. Borwein, M. López de Prado and Q. J. Zhu, "The
//!   Probability of Backtest Overfitting", Journal of Computational Finance
//!   20(4), 2017 (CSCV and PBO). With `k = N/2` the PBO here is theirs.

use super::engine::{self, Asset, SimConfig};
use super::rules::StrategyDef;
use super::stats::{self, Band};
use super::{Bars, date};
use anyhow::{Result, bail};
use serde::Serialize;
use std::collections::BTreeMap;
use std::ops::Range;

/// Most splits one run may have: C(N, k) grows fast.
pub const MAX_SPLITS: usize = 1_000;
/// Fewest bars in a group.
pub const MIN_GROUP_BARS: usize = 20;
/// Default `--purge`, in bars.
pub const DEFAULT_PURGE: usize = 5;

/// `--groups`, `--test-groups`, `--purge`, `--embargo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub groups: usize,
    pub test_groups: usize,
    pub purge: usize,
    /// `None`: 1% of the bars cut into groups, rounded up (López de Prado's
    /// rule of thumb).
    pub embargo: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Split {
    /// The test groups, numbered from 1.
    pub test_groups: Vec<usize>,
    /// Parameters that won the train bars.
    pub params: BTreeMap<String, f64>,
    pub train_bars: usize,
    pub test_bars: usize,
    /// Annualised Sharpe of the chosen parameters on the train bars.
    pub in_sample_sharpe: f64,
    /// ... and on the test bars.
    pub out_of_sample_sharpe: f64,
    /// Where the chosen parameters rank on the test bars among all of them:
    /// 1 is the worst, ties share the average rank.
    pub out_of_sample_rank: f64,
    /// ln(ω / (1 − ω)) with ω = rank ÷ (parameter sets + 1); 0 or below is
    /// the bottom half. `None` with one parameter set.
    pub logit: Option<f64>,
}

/// One complete out-of-sample path through the history.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct PathStats {
    pub sharpe: f64,
    #[serde(rename = "return_percent")]
    pub return_pct: f64,
    #[serde(rename = "max_drawdown_percent")]
    pub max_drawdown_pct: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Cpcv {
    pub groups: usize,
    pub test_groups: usize,
    pub purge_bars: usize,
    pub embargo_bars: usize,
    /// First and last bar cut into groups: the strategy's warm-up is left out.
    pub start: String,
    pub end: String,
    pub bars: usize,
    /// Parameter sets tried in every split: the trials.
    pub combos: usize,
    pub splits: Vec<Split>,
    pub paths: Vec<PathStats>,
    /// Over the paths.
    pub path_sharpe: Band,
    pub path_return_percent: Band,
    /// Share of paths with a Sharpe ratio above 0, in percent.
    pub positive_paths_percent: f64,
    /// Probability of Backtest Overfitting, 0–1. `None` with one parameter
    /// set: there is no selection to overfit.
    pub pbo: Option<f64>,
}

/// C(n, k), saturating.
pub fn binomial(n: usize, k: usize) -> usize {
    if k > n {
        return 0;
    }
    let k = k.min(n - k);
    let mut c: u128 = 1;
    for i in 0..k {
        c = c * (n - i) as u128 / (i + 1) as u128;
        if c > usize::MAX as u128 {
            return usize::MAX;
        }
    }
    c as usize
}

/// Every `k`-subset of `0..n`, in lexicographic order.
fn combinations(n: usize, k: usize) -> Vec<Vec<usize>> {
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

/// `range` cut into `n` contiguous groups whose sizes differ by at most
/// one (the first ones take the remainder).
pub fn group_ranges(range: Range<usize>, n: usize) -> Vec<Range<usize>> {
    let (len, n) = (range.len(), n.max(1));
    let (size, extra) = (len / n, len % n);
    let mut start = range.start;
    (0..n)
        .map(|g| {
            let end = start + size + usize::from(g < extra);
            let r = start..end;
            start = end;
            r
        })
        .collect()
}

/// The train bars of a split: every group not in `test`, less the `purge`
/// bars before and the `embargo` bars after each test group.
pub fn train_ranges(
    groups: &[Range<usize>],
    test: &[usize],
    purge: usize,
    embargo: usize,
) -> Vec<Range<usize>> {
    let (Some(first), Some(last)) = (groups.first(), groups.last()) else {
        return Vec::new();
    };
    let (lo, hi) = (first.start, last.end);
    let mut keep = vec![true; hi - lo];
    for &g in test {
        let r = &groups[g];
        let purged = r.start.saturating_sub(purge).max(lo)..r.start;
        let embargoed = r.end..(r.end + embargo).min(hi);
        for i in r.clone().chain(purged).chain(embargoed) {
            keep[i - lo] = false;
        }
    }
    runs(&keep, lo)
}

/// The test bars of a split, adjacent groups merged.
fn test_ranges(groups: &[Range<usize>], test: &[usize]) -> Vec<Range<usize>> {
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

/// Runs of `true` in `mask` as ranges, offset by `lo`.
fn runs(mask: &[bool], lo: usize) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut start = None;
    for (i, &k) in mask.iter().chain(std::iter::once(&false)).enumerate() {
        match (k, start) {
            (true, None) => start = Some(i),
            (false, Some(s)) => {
                out.push(lo + s..lo + i);
                start = None;
            }
            _ => {}
        }
    }
    out
}

fn bars_in(ranges: &[Range<usize>]) -> usize {
    ranges.iter().map(Range::len).sum()
}

/// Annualised Sharpe ratio (risk-free 0, sample standard deviation) of the
/// returns in `ranges`; 0 when they do not vary.
fn sharpe_over(r: &[f64], ranges: &[Range<usize>], periods_per_year: f64) -> f64 {
    let n = bars_in(ranges);
    if n < 2 {
        return 0.0;
    }
    let values = || ranges.iter().flat_map(|g| r[g.clone()].iter().copied());
    let mean = values().sum::<f64>() / n as f64;
    let var = values().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1) as f64;
    if var > 0.0 {
        mean / var.sqrt() * periods_per_year.sqrt()
    } else {
        0.0
    }
}

/// Rank of `values[i]` among `values`, from 1 (lowest); ties share the
/// average rank.
fn rank(values: &[f64], i: usize) -> f64 {
    let v = values[i];
    let below = values.iter().filter(|x| **x < v).count();
    let tied = values.iter().filter(|x| **x == v).count().saturating_sub(1);
    1.0 + below as f64 + tied as f64 / 2.0
}

/// One split, scored: see [`Split`].
pub(crate) struct Scored {
    pub test: Vec<usize>,
    /// Index of the parameter set that won the train bars.
    pub best: usize,
    pub train_bars: usize,
    pub test_bars: usize,
    pub in_sample: f64,
    pub out_of_sample: f64,
    pub rank: f64,
    pub logit: Option<f64>,
}

/// What [`cross_validate`] finds.
pub(crate) struct Outcome {
    pub splits: Vec<Scored>,
    pub paths: Vec<PathStats>,
    pub pbo: Option<f64>,
}

/// The cross-validation itself, on one daily-return series per parameter
/// set (`returns[c][t]`, all the same length, at least one series).
pub(crate) fn cross_validate(
    returns: &[Vec<f64>],
    groups: &[Range<usize>],
    test_groups: usize,
    purge: usize,
    embargo: usize,
    periods_per_year: f64,
) -> Outcome {
    let combos = returns.len();
    let n = groups.len();
    let mut out = Outcome {
        splits: Vec::new(),
        paths: Vec::new(),
        pbo: None,
    };
    for test in combinations(n, test_groups) {
        let train = train_ranges(groups, &test, purge, embargo);
        let tested = test_ranges(groups, &test);
        let is: Vec<f64> = returns
            .iter()
            .map(|r| sharpe_over(r, &train, periods_per_year))
            .collect();
        let oos: Vec<f64> = returns
            .iter()
            .map(|r| sharpe_over(r, &tested, periods_per_year))
            .collect();
        // The first parameter set wins a tie.
        let best = (0..combos).fold(0, |b, c| if is[c] > is[b] { c } else { b });
        let rank = rank(&oos, best);
        let logit = (combos > 1).then(|| {
            let w = rank / (combos + 1) as f64;
            (w / (1.0 - w)).ln()
        });
        out.splits.push(Scored {
            test,
            best,
            train_bars: bars_in(&train),
            test_bars: bars_in(&tested),
            in_sample: is[best],
            out_of_sample: oos[best],
            rank,
            logit,
        });
    }
    if combos > 1 && !out.splits.is_empty() {
        let low = out
            .splits
            .iter()
            .filter(|s| s.logit.is_some_and(|l| l <= 0.0))
            .count();
        out.pbo = Some(low as f64 / out.splits.len() as f64);
    }

    // Path j takes, for every group, the j-th split (in order) that tests it.
    let per_group: Vec<Vec<usize>> = (0..n)
        .map(|g| {
            out.splits
                .iter()
                .filter(|s| s.test.contains(&g))
                .map(|s| s.best)
                .collect()
        })
        .collect();
    let paths = per_group.iter().map(Vec::len).min().unwrap_or(0);
    for j in 0..paths {
        let r: Vec<f64> = groups
            .iter()
            .zip(&per_group)
            .flat_map(|(g, picks)| returns[picks[j]][g.clone()].iter().copied())
            .collect();
        let mut curve = Vec::with_capacity(r.len() + 1);
        curve.push(1.0);
        let mut v = 1.0;
        for x in &r {
            v *= 1.0 + x;
            curve.push(v);
        }
        out.paths.push(PathStats {
            sharpe: sharpe_over(&r, std::slice::from_ref(&(0..r.len())), periods_per_year),
            return_pct: (v - 1.0) * 100.0,
            max_drawdown_pct: stats::max_drawdown_pct(&curve),
        });
    }
    out
}

/// Run CPCV for `def` on `symbol`'s `bars` with the settings in `cfg`.
pub fn run(
    def: &StrategyDef,
    symbol: &str,
    bars: &Bars,
    cfg: &SimConfig,
    settings: Settings,
) -> Result<Cpcv> {
    let Settings {
        groups: n,
        test_groups: k,
        purge,
        embargo,
    } = settings;
    if n < 2 {
        bail!("--groups must be 2 or more");
    }
    if k == 0 || k >= n {
        bail!("--test-groups must be at least 1 and below --groups ({n})");
    }
    let splits = binomial(n, k);
    if splits > MAX_SPLITS {
        bail!(
            "--groups {n} --test-groups {k} make {splits} splits; keep it at {MAX_SPLITS} or \
             fewer (e.g. --groups 10 --test-groups 3)"
        );
    }

    let mut returns = Vec::new();
    let mut params = Vec::new();
    let mut warmup = 0;
    for combo in def.grid_combos() {
        let s = def.compile_with(&combo)?;
        warmup = warmup.max(s.lookback());
        let signals = s.signals(bars)?;
        let c = SimConfig {
            stop_loss_pct: s.stop_loss_pct,
            take_profit_pct: s.take_profit_pct,
            execution: s.execution.clone(),
            ..cfg.clone()
        };
        let r = engine::simulate(
            &[Asset {
                symbol,
                bars,
                signals: &signals,
            }],
            &c,
        );
        if r.equity.len() != bars.len() {
            bail!("{symbol} has more than one bar on a day; CPCV needs one bar per day");
        }
        let curve = stats::curve(&r);
        returns.push(
            curve
                .windows(2)
                .map(|w| if w[0] != 0.0 { w[1] / w[0] - 1.0 } else { 0.0 })
                .collect::<Vec<f64>>(),
        );
        params.push(s.params);
    }

    let start = warmup.min(bars.len());
    let usable = bars.len() - start;
    if usable < n * MIN_GROUP_BARS {
        bail!(
            "Not enough history for CPCV: {usable} daily bars after the strategy's {start}-bar \
             warm-up, need {} ({n} groups × {MIN_GROUP_BARS}). Use a longer period (-p 10y or \
             max) or fewer --groups",
            n * MIN_GROUP_BARS
        );
    }
    let groups = group_ranges(start..bars.len(), n);
    let embargo = embargo.unwrap_or_else(|| usable.div_ceil(100));
    let o = cross_validate(&returns, &groups, k, purge, embargo, cfg.periods_per_year);
    if let Some((i, s)) = o
        .splits
        .iter()
        .enumerate()
        .find(|(_, s)| s.train_bars < MIN_GROUP_BARS)
    {
        bail!(
            "--purge {purge} and --embargo {embargo} leave split {} with {} train bars; use \
             smaller ones or fewer --test-groups",
            i + 1,
            s.train_bars
        );
    }

    let mut sharpes: Vec<f64> = o.paths.iter().map(|p| p.sharpe).collect();
    let mut rets: Vec<f64> = o.paths.iter().map(|p| p.return_pct).collect();
    let positive = sharpes.iter().filter(|s| **s > 0.0).count();
    Ok(Cpcv {
        groups: n,
        test_groups: k,
        purge_bars: purge,
        embargo_bars: embargo,
        start: date(bars.time[start]),
        end: date(bars.time[bars.len() - 1]),
        bars: usable,
        combos: returns.len(),
        splits: o
            .splits
            .iter()
            .map(|s| Split {
                test_groups: s.test.iter().map(|g| g + 1).collect(),
                params: params[s.best].clone(),
                train_bars: s.train_bars,
                test_bars: s.test_bars,
                in_sample_sharpe: s.in_sample,
                out_of_sample_sharpe: s.out_of_sample,
                out_of_sample_rank: s.rank,
                logit: s.logit,
            })
            .collect(),
        positive_paths_percent: positive as f64 / o.paths.len().max(1) as f64 * 100.0,
        path_sharpe: stats::band(&mut sharpes),
        path_return_percent: stats::band(&mut rets),
        paths: o.paths,
        pbo: o.pbo,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backtest::costs::CostModel;
    use crate::backtest::engine::Fill;
    use crate::backtest::rules;

    #[test]
    fn split_and_path_counts() {
        assert_eq!(binomial(6, 2), 15);
        assert_eq!(binomial(10, 5), 252);
        assert_eq!(binomial(16, 8), 12_870);
        assert_eq!(binomial(3, 4), 0);
        let c = combinations(6, 2);
        assert_eq!(c.len(), 15);
        assert_eq!(c[0], [0, 1]);
        assert_eq!(c[1], [0, 2]);
        assert_eq!(c[14], [4, 5]);
        assert!(c.windows(2).all(|w| w[0] < w[1]));
        // Each group is tested in C(5, 1) = 5 splits: φ = 2/6 · 15 = 5 paths.
        for g in 0..6 {
            assert_eq!(c.iter().filter(|t| t.contains(&g)).count(), 5);
        }
        assert_eq!(combinations(4, 4), [vec![0, 1, 2, 3]]);
    }

    #[test]
    fn groups_cover_the_range_evenly() {
        let g = group_ranges(10..110, 6);
        assert_eq!(
            g.iter().map(Range::len).collect::<Vec<_>>(),
            [17, 17, 17, 17, 16, 16]
        );
        assert_eq!(g[0].start, 10);
        assert_eq!(g[5].end, 110);
        assert!(g.windows(2).all(|w| w[0].end == w[1].start));
    }

    /// Five groups of ten bars (0..50), purge 3, embargo 2.
    #[test]
    // A list holding one range is the expected value here, not a mistake.
    #[allow(clippy::single_range_in_vec_init)]
    fn purge_and_embargo_drop_train_bars_around_each_test_group() {
        let g = group_ranges(0..50, 5);
        // Test group 1 (10..20): 7..10 purged, 20..22 embargoed.
        assert_eq!(train_ranges(&g, &[1], 3, 2), [0..7, 22..50]);
        // The first group has nothing before it to purge.
        assert_eq!(train_ranges(&g, &[0], 3, 2), [12..50]);
        // The last group has nothing after it to embargo.
        assert_eq!(train_ranges(&g, &[4], 3, 2), [0..37]);
        // Adjacent test groups (10..30): the embargo after group 1 falls in
        // group 2, which is tested anyway.
        assert_eq!(train_ranges(&g, &[1, 2], 3, 2), [0..7, 32..50]);
        assert_eq!(test_ranges(&g, &[1, 2]), [10..30]);
        // Two separate test groups: purge and embargo around each.
        assert_eq!(train_ranges(&g, &[1, 3], 3, 2), [0..7, 22..27, 42..50]);
        assert_eq!(test_ranges(&g, &[1, 3]), [10..20, 30..40]);
        // Without purge or embargo, train and test bars partition the range.
        for test in combinations(5, 2) {
            let train = bars_in(&train_ranges(&g, &test, 0, 0));
            assert_eq!(train + bars_in(&test_ranges(&g, &test)), 50);
        }
    }

    /// Returns that alternate around `mean`, so they have a spread.
    fn wiggle(n: usize, mean: f64) -> Vec<f64> {
        (0..n)
            .map(|i| mean + if i % 2 == 0 { 0.005 } else { -0.005 })
            .collect()
    }

    #[test]
    fn pbo_is_one_when_the_train_winner_always_loses_out_of_sample() {
        // Set A earns in the first half and loses in the second; set B the
        // reverse. With two groups, each split's train winner is the one
        // that loses on the test group.
        let a = [wiggle(40, 0.002), wiggle(40, -0.002)].concat();
        let b = [wiggle(40, -0.002), wiggle(40, 0.002)].concat();
        let g = group_ranges(0..80, 2);
        let o = cross_validate(&[a, b], &g, 1, 0, 0, 252.0);
        assert_eq!(o.splits.len(), 2);
        assert_eq!(o.pbo, Some(1.0));
        for s in &o.splits {
            assert!(
                s.in_sample > 0.0 && s.out_of_sample < 0.0,
                "IS {} OOS {}",
                s.in_sample,
                s.out_of_sample
            );
            assert_eq!(s.rank, 1.0); // the worst out of sample
        }
    }

    #[test]
    fn pbo_is_zero_when_one_parameter_set_dominates() {
        let good = wiggle(120, 0.003);
        let bad = wiggle(120, -0.001);
        let flat = vec![0.0; 120];
        let g = group_ranges(0..120, 6);
        let o = cross_validate(&[bad, good, flat], &g, 2, 2, 2, 252.0);
        assert_eq!(o.splits.len(), 15);
        assert_eq!(o.pbo, Some(0.0));
        assert!(o.splits.iter().all(|s| s.best == 1 && s.rank == 3.0));
        // ω = 3/4: logit ln 3.
        assert!((o.splits[0].logit.unwrap() - 3f64.ln()).abs() < 1e-12);
        assert_eq!(o.paths.len(), 5);
        assert!(o.paths.iter().all(|p| p.sharpe > 0.0));
        // One parameter set: nothing was selected, so no PBO.
        let one = cross_validate(&[wiggle(120, 0.001)], &g, 2, 0, 0, 252.0);
        assert_eq!(one.pbo, None);
        assert!(one.splits.iter().all(|s| s.logit.is_none()));
    }

    fn cyclic(n: usize) -> Bars {
        let closes: Vec<f64> = (0..n)
            .map(|i| {
                let t = i as f64;
                100.0 + (t * 0.09).sin() * 10.0 + (t * 0.37).sin() * 3.0 + t * 0.01
            })
            .collect();
        let mut b = Bars::from_closes(&closes);
        for i in 0..n {
            b.open[i] = if i == 0 { closes[0] } else { closes[i - 1] };
            b.high[i] = b.open[i].max(b.close[i]) * 1.005;
            b.low[i] = b.open[i].min(b.close[i]) * 0.995;
        }
        b
    }

    #[test]
    fn a_grid_strategy_on_fixture_bars() {
        let bars = cyclic(700);
        let def = rules::load("rsi").unwrap();
        let cfg = SimConfig::single(100_000.0, Fill::NextOpen, CostModel::in_delivery());
        let settings = Settings {
            groups: 6,
            test_groups: 2,
            purge: DEFAULT_PURGE,
            embargo: None,
        };
        let r = run(&def, "SYN.NS", &bars, &cfg, settings).unwrap();
        assert_eq!(r.combos, 9);
        assert_eq!(r.splits.len(), 15);
        assert_eq!(r.paths.len(), 5);
        // rsi(14) warms up over 15 bars; 1% of the remaining 685 is 7.
        assert_eq!(r.bars, 685);
        assert_eq!(r.embargo_bars, 7);
        let pbo = r.pbo.unwrap();
        assert!((0.0..=1.0).contains(&pbo));
        for s in &r.splits {
            assert!([25.0, 30.0, 35.0].contains(&s.params["oversold"]));
            assert!(s.train_bars + s.test_bars < r.bars);
            assert!((1.0..=9.0).contains(&s.out_of_sample_rank));
        }
        assert!(r.path_sharpe.p05 <= r.path_sharpe.p50);
        assert!(r.path_sharpe.p50 <= r.path_sharpe.p95);
        // Deterministic.
        let again = run(&def, "SYN.NS", &bars, &cfg, settings).unwrap();
        assert_eq!(
            serde_json::to_value(&r).unwrap(),
            serde_json::to_value(&again).unwrap()
        );
    }

    #[test]
    fn settings_are_checked() {
        let bars = cyclic(300);
        let def = rules::load("rsi").unwrap();
        let cfg = SimConfig::single(100_000.0, Fill::NextOpen, CostModel::none());
        let run_with = |groups, test_groups, purge, embargo| {
            let s = Settings {
                groups,
                test_groups,
                purge,
                embargo,
            };
            format!("{:#}", run(&def, "SYN.NS", &bars, &cfg, s).unwrap_err())
        };
        assert!(run_with(1, 1, 0, None).contains("--groups"));
        assert!(run_with(6, 6, 0, None).contains("below --groups"));
        assert!(run_with(16, 8, 0, None).contains("12870 splits"));
        assert!(run_with(20, 2, 0, None).contains("Not enough history"));
        assert!(run_with(6, 5, 100, Some(100)).contains("train bars"));
    }
}
