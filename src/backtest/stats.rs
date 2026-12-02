//! How much a backtest's Sharpe ratio can be trusted.
//!
//! - Probabilistic Sharpe Ratio (PSR): the probability that the true Sharpe
//!   ratio is above a benchmark, given how many returns were observed and
//!   how skewed and fat-tailed they were.
//! - Deflated Sharpe Ratio (DSR): the PSR against the best Sharpe ratio that
//!   luck alone would produce after trying `N` parameter sets. Trying many
//!   variants and keeping the best one inflates the Sharpe ratio; the DSR
//!   takes that selection back out.
//!
//! - Monte Carlo: the backtest's daily returns, or its trades, drawn again
//!   with replacement (fixed seed) to show the spread of final equity, CAGR
//!   and drawdown that the same edge could have produced in another order.
//!
//! All of these describe the historical sample only. They are not a forecast.
//!
//! References:
//! - D. H. Bailey and M. López de Prado, "The Sharpe Ratio Efficient
//!   Frontier", Journal of Risk 15(2), 2012 (PSR, eq. 6 there).
//! - D. H. Bailey and M. López de Prado, "The Deflated Sharpe Ratio:
//!   Correcting for Selection Bias, Backtest Overfitting and Non-Normality",
//!   Journal of Portfolio Management 40(5), 2014 (DSR, eqs. 1-2 there).

use super::engine::{self, Asset, SimConfig, SimResult, Trade};
use super::rules::StrategyDef;
use super::{Bars, date};
use anyhow::Result;
use serde::{Deserialize, Serialize};

/// Euler-Mascheroni constant γ.
const EULER_GAMMA: f64 = std::f64::consts::EULER_GAMMA;

/// Standard normal CDF Φ(x), accurate to about 1e-14: Hart's (1968)
/// rational approximation as given by G. West, "Better approximations to
/// cumulative normal functions", Wilmott Magazine, 2005.
pub fn norm_cdf(x: f64) -> f64 {
    let z = x.abs();
    let tail = if z > 37.0 {
        0.0
    } else {
        let e = (-z * z / 2.0).exp();
        if z < 7.071_067_811_865_47 {
            let n = (((((0.035_262_496_599_891_1 * z + 0.700_383_064_443_688) * z
                + 6.373_962_203_531_65)
                * z
                + 33.912_866_078_383)
                * z
                + 112.079_291_497_871)
                * z
                + 221.213_596_169_931)
                * z
                + 220.206_867_912_376;
            let d = ((((((0.088_388_347_648_318_4 * z + 1.755_667_163_182_64) * z
                + 16.064_177_579_207)
                * z
                + 86.780_732_202_946_1)
                * z
                + 296.564_248_779_674)
                * z
                + 637.333_633_378_831)
                * z
                + 793.826_512_519_948)
                * z
                + 440.413_735_824_752;
            e * n / d
        } else {
            let b = z + 1.0 / (z + 2.0 / (z + 3.0 / (z + 4.0 / (z + 0.65))));
            e / b / 2.506_628_274_631
        }
    };
    if x > 0.0 { 1.0 - tail } else { tail }
}

/// Inverse standard normal CDF Φ⁻¹(p) for 0 < p < 1: Acklam's rational
/// approximation (relative error below 1.2e-9), refined by one Halley step.
pub fn norm_ppf(p: f64) -> f64 {
    if p <= 0.0 {
        return f64::NEG_INFINITY;
    }
    if p >= 1.0 {
        return f64::INFINITY;
    }
    const A: [f64; 6] = [
        -3.969_683_028_665_376e1,
        2.209_460_984_245_205e2,
        -2.759_285_104_469_687e2,
        1.383_577_518_672_69e2,
        -3.066_479_806_614_716e1,
        2.506_628_277_459_239,
    ];
    const B: [f64; 5] = [
        -5.447_609_879_822_406e1,
        1.615_858_368_580_409e2,
        -1.556_989_798_598_866e2,
        6.680_131_188_771_972e1,
        -1.328_068_155_288_572e1,
    ];
    const C: [f64; 6] = [
        -7.784_894_002_430_293e-3,
        -3.223_964_580_411_365e-1,
        -2.400_758_277_161_838,
        -2.549_732_539_343_734,
        4.374_664_141_464_968,
        2.938_163_982_698_783,
    ];
    const D: [f64; 4] = [
        7.784_695_709_041_462e-3,
        3.224_671_290_700_398e-1,
        2.445_134_137_142_996,
        3.754_408_661_907_416,
    ];
    let tail = |q: f64| {
        (((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    };
    let x = if p < 0.024_25 {
        tail((-2.0 * p.ln()).sqrt())
    } else if p > 1.0 - 0.024_25 {
        -tail((-2.0 * (1.0 - p).ln()).sqrt())
    } else {
        let q = p - 0.5;
        let r = q * q;
        (((((A[0] * r + A[1]) * r + A[2]) * r + A[3]) * r + A[4]) * r + A[5]) * q
            / (((((B[0] * r + B[1]) * r + B[2]) * r + B[3]) * r + B[4]) * r + 1.0)
    };
    // Halley refinement against the CDF above.
    let e = norm_cdf(x) - p;
    let u = e * (2.0 * std::f64::consts::PI).sqrt() * (x * x / 2.0).exp();
    x - u / (1.0 + x * u / 2.0)
}

/// Per-period Sharpe ratio and the shape of the returns behind it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Moments {
    /// Mean ÷ sample standard deviation, not annualised.
    pub sharpe: f64,
    /// Number of returns.
    pub n: usize,
    pub skewness: f64,
    /// Raw kurtosis (3 for a normal distribution, not excess kurtosis).
    pub kurtosis: f64,
}

/// Moments of the period-to-period returns of an equity curve. `None` with
/// fewer than three returns or no variation.
pub fn moments(curve: &[f64]) -> Option<Moments> {
    let r: Vec<f64> = curve
        .windows(2)
        .filter(|w| w[0] != 0.0)
        .map(|w| w[1] / w[0] - 1.0)
        .collect();
    let n = r.len();
    if n < 3 {
        return None;
    }
    let nf = n as f64;
    let mean = r.iter().sum::<f64>() / nf;
    let central = |k: i32| r.iter().map(|x| (x - mean).powi(k)).sum::<f64>() / nf;
    let (m2, m3, m4) = (central(2), central(3), central(4));
    if m2 <= 0.0 {
        return None;
    }
    let sd = (m2 * nf / (nf - 1.0)).sqrt();
    Some(Moments {
        sharpe: mean / sd,
        n,
        skewness: m3 / m2.powf(1.5),
        kurtosis: m4 / (m2 * m2),
    })
}

/// Probabilistic Sharpe Ratio: P(true Sharpe > `benchmark`), both per period.
///
/// PSR(SR*) = Φ( (SR − SR*) · √(T − 1) / √(1 − γ₃·SR + (γ₄ − 1)/4 · SR²) )
///
/// with T returns, skewness γ₃ and raw kurtosis γ₄ (Bailey & López de
/// Prado 2012, eq. 6). `None` when the denominator is not positive.
pub fn probabilistic_sharpe(m: &Moments, benchmark: f64) -> Option<f64> {
    let sr = m.sharpe;
    let var = 1.0 - m.skewness * sr + (m.kurtosis - 1.0) / 4.0 * sr * sr;
    (var > 0.0 && m.n > 1)
        .then(|| norm_cdf((sr - benchmark) * ((m.n - 1) as f64).sqrt() / var.sqrt()))
}

/// The Sharpe ratio expected from the best of `trials` unskilled strategies
/// whose Sharpe ratios vary with `variance` (per period):
///
/// SR₀ = √V · ( (1 − γ)·Φ⁻¹(1 − 1/N) + γ·Φ⁻¹(1 − 1/(N·e)) )
///
/// (Bailey & López de Prado 2014, eq. 2; γ is the Euler-Mascheroni
/// constant). Zero for a single trial.
pub fn expected_max_sharpe(trials: usize, variance: f64) -> f64 {
    if trials < 2 || variance <= 0.0 {
        return 0.0;
    }
    let n = trials as f64;
    variance.sqrt()
        * ((1.0 - EULER_GAMMA) * norm_ppf(1.0 - 1.0 / n)
            + EULER_GAMMA * norm_ppf(1.0 - 1.0 / (n * std::f64::consts::E)))
}

/// Deflated Sharpe Ratio: the PSR against [`expected_max_sharpe`].
pub fn deflated_sharpe(m: &Moments, trials: usize, variance: f64) -> Option<f64> {
    probabilistic_sharpe(m, expected_max_sharpe(trials, variance))
}

/// PSR and DSR for a backtest, as reported.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct SharpeTest {
    /// P(true Sharpe > 0) from this sample.
    pub probabilistic_sharpe: f64,
    /// P(true Sharpe > what the best of `trials` random variants would show).
    pub deflated_sharpe: f64,
    /// Parameter sets tried: the `[grid]` combinations, plus the reported
    /// parameters when they are not one of them (1 without a grid).
    pub trials: usize,
    /// Annualised Sharpe that luck alone would give the best trial.
    pub expected_max_sharpe: f64,
    pub skewness: f64,
    pub kurtosis: f64,
    pub observations: usize,
}

/// PSR and DSR for `curve`, where `trial_sharpes` holds one per-period
/// Sharpe ratio for every parameter set tried, the reported one included
/// (see [`trial_sharpe`]). With fewer than two trials, or no spread between
/// them, nothing is deflated and the DSR equals the PSR.
pub fn sharpe_test(
    curve: &[f64],
    trial_sharpes: &[f64],
    periods_per_year: f64,
) -> Option<SharpeTest> {
    let m = moments(curve)?;
    let trials = trial_sharpes.len().max(1);
    let variance = sample_variance(trial_sharpes).unwrap_or(0.0);
    let sr0 = expected_max_sharpe(trials, variance);
    Some(SharpeTest {
        probabilistic_sharpe: probabilistic_sharpe(&m, 0.0)?,
        deflated_sharpe: probabilistic_sharpe(&m, sr0)?,
        trials,
        expected_max_sharpe: sr0 * periods_per_year.sqrt(),
        skewness: m.skewness,
        kurtosis: m.kurtosis,
        observations: m.n,
    })
}

/// The equity curve with the starting capital in front.
pub fn curve(r: &SimResult) -> Vec<f64> {
    let mut c = Vec::with_capacity(r.equity.len() + 1);
    c.push(r.capital);
    c.extend_from_slice(&r.equity);
    c
}

/// One trial's per-period Sharpe ratio. A curve with no variation (a
/// parameter set that never traded) earned nothing over cash: 0. It still
/// counts as a trial.
pub fn trial_sharpe(curve: &[f64]) -> f64 {
    moments(curve).map_or(0.0, |m| m.sharpe)
}

/// Per-period Sharpe ratio of every parameter set in the strategy's grid,
/// plus its current parameters when the grid does not contain them, each
/// run over the same bars with the same settings. These are the trials the
/// Deflated Sharpe Ratio corrects for; there is one per parameter set.
pub fn grid_trials(def: &StrategyDef, data: &[(&str, &Bars)], cfg: &SimConfig) -> Result<Vec<f64>> {
    let mut combos = def.grid_combos();
    if !combos.contains(&def.params) {
        combos.push(def.params.clone());
    }
    let mut out = Vec::with_capacity(combos.len());
    for combo in combos {
        let s = def.compile_with(&combo)?;
        let signals = data
            .iter()
            .map(|(_, b)| s.signals(b))
            .collect::<Result<Vec<_>>>()?;
        let assets: Vec<Asset> = data
            .iter()
            .zip(&signals)
            .map(|((symbol, bars), signals)| Asset {
                symbol,
                bars,
                signals,
            })
            .collect();
        let c = SimConfig {
            stop_loss_pct: s.stop_loss_pct,
            take_profit_pct: s.take_profit_pct,
            execution: s.execution.clone(),
            ..cfg.clone()
        };
        out.push(trial_sharpe(&curve(&engine::simulate(&assets, &c))));
    }
    Ok(out)
}

fn sample_variance(v: &[f64]) -> Option<f64> {
    if v.len() < 2 {
        return None;
    }
    let n = v.len() as f64;
    let mean = v.iter().sum::<f64>() / n;
    Some(v.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1.0))
}

// ── Bootstrap ──

/// SplitMix64: small, fast, and the same sequence on every platform and
/// release (a library generator may change its algorithm).
pub(crate) struct Rng(u64);

impl Rng {
    /// Stream `stream` of `seed`: path `p` draws the same returns whatever
    /// the horizon, so a band at `n` bars matches the cone at `n`.
    pub(crate) fn new(seed: u64, stream: u64) -> Rng {
        Rng(seed ^ stream.wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15))
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `0..n` (`n` > 0).
    pub(crate) fn index(&mut self, n: usize) -> usize {
        ((u128::from(self.next_u64()) * n as u128) >> 64) as usize
    }
}

/// Fifth, fiftieth and ninety-fifth percentiles.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Band {
    pub p05: f64,
    pub p50: f64,
    pub p95: f64,
}

impl Band {
    pub(crate) fn map(self, f: impl Fn(f64) -> f64) -> Band {
        Band {
            p05: f(self.p05),
            p50: f(self.p50),
            p95: f(self.p95),
        }
    }
}

/// Linear-interpolated percentile `q` (0–1) of sorted values.
fn percentile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let pos = q * (sorted.len() - 1) as f64;
    let (lo, hi) = (pos.floor() as usize, pos.ceil() as usize);
    sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo as f64)
}

/// P05, P50 and P95 of `values` (sorted in place).
pub(crate) fn band(values: &mut [f64]) -> Band {
    values.sort_by(f64::total_cmp);
    Band {
        p05: percentile(values, 0.05),
        p50: percentile(values, 0.50),
        p95: percentile(values, 0.95),
    }
}

/// Largest fall from a peak, in percent (positive).
pub(crate) fn max_drawdown_pct(curve: &[f64]) -> f64 {
    let mut peak = f64::NEG_INFINITY;
    let mut worst = 0.0_f64;
    for &v in curve {
        peak = peak.max(v);
        if peak > 0.0 {
            worst = worst.max((peak - v) / peak);
        }
    }
    worst * 100.0
}

// ── Monte Carlo ──

/// Paths behind every Monte Carlo band.
pub const MONTE_CARLO_PATHS: usize = 2_000;
/// Seed of the Monte Carlo bootstrap, so the bands never change between runs.
pub const MONTE_CARLO_SEED: u64 = 394;

/// What a backtest's result could have been with the same returns in
/// another order and mix (`--monte-carlo`).
#[derive(Debug, Clone, Serialize)]
pub struct MonteCarlo {
    pub seed: u64,
    pub paths: usize,
    /// Each path draws the equity curve's daily returns with replacement,
    /// as many as the backtest had. `None` under two daily returns.
    pub daily: Option<Outcomes>,
    /// Each path draws the closed trades with replacement, as many as the
    /// backtest had, each as its net P&L after tax over the account's value
    /// at the close before it opened. Interest on idle cash is left out;
    /// drawdown is measured from trade to trade. `None` without trades.
    pub trades: Option<Outcomes>,
}

/// P05 / P50 / P95 over the paths.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Outcomes {
    /// Draws per path: daily returns, or trades.
    pub draws: usize,
    pub final_equity: Band,
    /// Over the backtest's calendar span; `None` under three months, as for
    /// the backtest's own CAGR.
    #[serde(rename = "cagr_percent")]
    pub cagr_pct: Option<Band>,
    #[serde(rename = "max_drawdown_percent")]
    pub max_drawdown_pct: Band,
    /// Share of paths that end below the starting capital, in percent.
    #[serde(rename = "loss_probability_percent")]
    pub loss_probability_pct: f64,
}

/// Monte Carlo bands for an equity curve that started at `capital`, with
/// its `trades`. Deterministic: the same inputs and `seed` give the same
/// bands.
pub fn monte_carlo(
    capital: f64,
    times: &[i64],
    equity: &[f64],
    trades: &[Trade],
    seed: u64,
    paths: usize,
) -> MonteCarlo {
    let years = match (times.first(), times.last()) {
        (Some(a), Some(b)) => (b - a) as f64 / (365.25 * 86_400.0),
        _ => 0.0,
    };
    let mut curve = Vec::with_capacity(equity.len() + 1);
    curve.push(capital);
    curve.extend_from_slice(equity);
    let daily: Vec<f64> = curve
        .windows(2)
        .filter(|w| w[0] != 0.0)
        .map(|w| w[1] / w[0] - 1.0)
        .collect();
    MonteCarlo {
        seed,
        paths,
        daily: (daily.len() >= 2).then(|| outcomes(&daily, capital, years, seed, 0, paths)),
        trades: {
            let r = trade_returns(capital, times, equity, trades);
            (!r.is_empty()).then(|| outcomes(&r, capital, years, seed, 1, paths))
        },
    }
}

/// Each trade's net P&L after tax as a share of the account's value at the
/// close before its entry (the capital, for a trade entered on the first day).
fn trade_returns(capital: f64, times: &[i64], equity: &[f64], trades: &[Trade]) -> Vec<f64> {
    let dates: Vec<String> = times.iter().map(|t| date(*t)).collect();
    trades
        .iter()
        .filter_map(|t| {
            let before = dates.partition_point(|d| d.as_str() < t.entry_date.as_str());
            let base = match before {
                0 => capital,
                i => equity.get(i - 1).copied().unwrap_or(capital),
            };
            (base > 0.0).then(|| (t.net_pnl - t.tax) / base)
        })
        .collect()
}

/// Bands of `paths` paths that each compound `returns.len()` draws from
/// `returns` (stream `tag` of `seed`).
fn outcomes(
    returns: &[f64],
    capital: f64,
    years: f64,
    seed: u64,
    tag: u64,
    paths: usize,
) -> Outcomes {
    let n = returns.len();
    let (mut finals, mut cagrs, mut drawdowns) = (
        Vec::with_capacity(paths),
        Vec::with_capacity(paths),
        Vec::with_capacity(paths),
    );
    let mut losses = 0usize;
    let mut curve = Vec::with_capacity(n + 1);
    for p in 0..paths {
        let mut rng = Rng::new(seed, (tag << 32) | p as u64);
        curve.clear();
        curve.push(1.0);
        let mut v = 1.0_f64;
        for _ in 0..n {
            v = (v * (1.0 + returns[rng.index(n)])).max(0.0);
            curve.push(v);
        }
        finals.push(capital * v);
        losses += usize::from(v < 1.0);
        cagrs.push(if v > 0.0 {
            (v.powf(1.0 / years) - 1.0) * 100.0
        } else {
            -100.0
        });
        drawdowns.push(max_drawdown_pct(&curve));
    }
    Outcomes {
        draws: n,
        final_equity: band(&mut finals),
        cagr_pct: (years >= 0.25).then(|| band(&mut cagrs)),
        max_drawdown_pct: band(&mut drawdowns),
        loss_probability_pct: losses as f64 / paths.max(1) as f64 * 100.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64, tol: f64) {
        assert!((a - b).abs() < tol, "got {a}, want {b}");
    }

    #[test]
    fn normal_distribution_reference_values() {
        close(norm_cdf(0.0), 0.5, 1e-12);
        close(norm_cdf(1.959_963_984_540_054), 0.975, 1e-12);
        close(norm_cdf(-1.0), 0.158_655_253_931_457_05, 1e-12);
        close(norm_ppf(0.975), 1.959_963_984_540_054, 1e-9);
        close(norm_ppf(0.99), 2.326_347_874_040_841, 1e-9);
        close(norm_ppf(0.001), -3.090_232_306_167_813_5, 1e-9);
    }

    /// The worked example in Bailey & López de Prado (2014), section 3:
    /// 100 trials whose annualised Sharpe ratios vary by 0.5, a best
    /// annualised Sharpe of 2.5 over 1,250 daily returns (250 a year) with
    /// skewness −3 and kurtosis 10. The paper gets SR₀ ≈ 0.1132 per day
    /// and DSR ≈ 0.9004.
    #[test]
    fn deflated_sharpe_matches_the_paper_example() {
        let variance = 0.5 / 250.0;
        let sr0 = expected_max_sharpe(100, variance);
        close(sr0, 0.1132, 1e-4);
        let m = Moments {
            sharpe: 2.5 / 250f64.sqrt(),
            n: 1_250,
            skewness: -3.0,
            kurtosis: 10.0,
        };
        close(deflated_sharpe(&m, 100, variance).unwrap(), 0.9004, 5e-4);
    }

    /// With normal returns (skewness 0, kurtosis 3) the PSR reduces to
    /// Φ(SR · √(T−1) / √(1 + SR²/2)). SR = 0.1 over 101 returns:
    /// 0.1 · 10 / √1.005 = 0.997509 → Φ = 0.840741.
    #[test]
    fn probabilistic_sharpe_for_normal_returns() {
        let m = Moments {
            sharpe: 0.1,
            n: 101,
            skewness: 0.0,
            kurtosis: 3.0,
        };
        close(probabilistic_sharpe(&m, 0.0).unwrap(), 0.840_741, 1e-5);
        // Against its own Sharpe ratio the probability is one half.
        close(probabilistic_sharpe(&m, 0.1).unwrap(), 0.5, 1e-9);
        // One trial: nothing to deflate.
        assert_eq!(deflated_sharpe(&m, 1, 0.01), probabilistic_sharpe(&m, 0.0));
    }

    #[test]
    fn negative_skew_and_fat_tails_lower_the_psr() {
        let normal = Moments {
            sharpe: 0.1,
            n: 252,
            skewness: 0.0,
            kurtosis: 3.0,
        };
        let crashy = Moments {
            skewness: -2.0,
            kurtosis: 12.0,
            ..normal
        };
        assert!(
            probabilistic_sharpe(&crashy, 0.0).unwrap()
                < probabilistic_sharpe(&normal, 0.0).unwrap()
        );
    }

    #[test]
    fn moments_of_a_curve() {
        // Returns +10%, −10%, +10%, −10%: mean 0, symmetric.
        let m = moments(&[100.0, 110.0, 99.0, 108.9, 98.01]).unwrap();
        close(m.sharpe, 0.0, 1e-12);
        close(m.skewness, 0.0, 1e-9);
        close(m.kurtosis, 1.0, 1e-9); // two-point distribution
        assert_eq!(m.n, 4);
        assert!(moments(&[100.0, 100.0, 100.0, 100.0]).is_none());
        assert!(moments(&[100.0, 101.0]).is_none());
    }

    #[test]
    fn every_attempted_combination_is_a_trial() {
        let def = crate::backtest::rules::StrategyDef::parse(
            "entry = \"close > $level\"\nexit = \"close < 50\"\n\
             [params]\nlevel = 5\n[grid]\nlevel = [10, 1000]",
            "t",
            "t.toml",
        )
        .unwrap();
        let closes: Vec<f64> = (0..60)
            .map(|i| 100.0 + (i as f64 * 0.5).sin() * 5.0)
            .collect();
        let bars = Bars::from_closes(&closes);
        let cfg = SimConfig::single(
            10_000.0,
            engine::Fill::NextOpen,
            crate::backtest::costs::CostModel::none(),
        );
        // level = 1000 never trades but counts (Sharpe 0), and the default
        // level = 5 is outside the grid, so it is added: three trials.
        let t = grid_trials(&def, &[("X", &bars)], &cfg).unwrap();
        assert_eq!(t.len(), 3);
        assert_eq!(t[1], 0.0);
        assert!(t[0] != 0.0 && t[2] != 0.0);
        // Defaults inside the grid are not counted twice.
        let pinned = def.with_params(&[("level".into(), 10.0)]).unwrap();
        assert_eq!(
            grid_trials(&pinned, &[("X", &bars)], &cfg).unwrap().len(),
            1
        );
    }

    fn trade(entry: &str, net_pnl: f64) -> Trade {
        Trade {
            symbol: "T".into(),
            entry_date: entry.into(),
            exit_date: entry.into(),
            qty: 1.0,
            entry_price: 100.0,
            exit_price: 100.0,
            gross_pnl: net_pnl,
            costs: 0.0,
            net_pnl,
            return_pct: 0.0,
            bars_held: 1,
            exit_reason: engine::ExitReason::Signal,
            tax: 0.0,
        }
    }

    /// Daily bar times from 2024-01-01.
    fn days(n: usize) -> Vec<i64> {
        (0..n as i64).map(|i| 1_704_067_200 + i * 86_400).collect()
    }

    #[test]
    fn monte_carlo_is_deterministic_and_ordered() {
        let equity: Vec<f64> = (1..=300)
            .map(|i| 100_000.0 * (1.0 + 0.0008 * i as f64 + 0.02 * (i as f64 * 0.7).sin()))
            .collect();
        let times = days(300);
        let trades = [
            trade("2024-02-01", 1_500.0),
            trade("2024-04-01", -800.0),
            trade("2024-07-01", 2_400.0),
        ];
        let a = monte_carlo(100_000.0, &times, &equity, &trades, 7, 500);
        let b = monte_carlo(100_000.0, &times, &equity, &trades, 7, 500);
        // Same seed, same bands.
        assert_eq!(
            serde_json::to_value(&a).unwrap(),
            serde_json::to_value(&b).unwrap()
        );
        // Another seed draws other paths.
        let c = monte_carlo(100_000.0, &times, &equity, &trades, 8, 500);
        assert_ne!(a.daily.unwrap().final_equity, c.daily.unwrap().final_equity);
        let d = a.daily.unwrap();
        assert_eq!(d.draws, 300);
        for band in [d.final_equity, d.max_drawdown_pct, d.cagr_pct.unwrap()] {
            assert!(band.p05 <= band.p50 && band.p50 <= band.p95, "{band:?}");
        }
        assert!((0.0..=100.0).contains(&d.loss_probability_pct));
        let t = a.trades.unwrap();
        assert_eq!(t.draws, 3);
        assert!(t.final_equity.p05 <= t.final_equity.p95);
    }

    #[test]
    fn monte_carlo_of_a_constant_return_has_no_spread() {
        // +1% a day for 100 days: every path is the same.
        let equity: Vec<f64> = (1..=100).map(|i| 1_000.0 * 1.01f64.powi(i)).collect();
        let mc = monte_carlo(1_000.0, &days(100), &equity, &[], 3, 200);
        let d = mc.daily.unwrap();
        let end = 1_000.0 * 1.01f64.powi(100);
        for v in [d.final_equity.p05, d.final_equity.p50, d.final_equity.p95] {
            assert!((v - end).abs() < 1e-6, "{v} vs {end}");
        }
        assert_eq!(d.max_drawdown_pct, Band::default());
        assert_eq!(d.loss_probability_pct, 0.0);
        // 99 calendar days span 0.27 years: enough to annualise.
        assert!(d.cagr_pct.is_some());
        // No trades: no trade bands.
        assert!(mc.trades.is_none());
        // Too short to annualise: no CAGR band.
        let short = monte_carlo(1_000.0, &days(10), &equity[..10], &[], 3, 50);
        assert!(short.daily.unwrap().cagr_pct.is_none());
    }

    #[test]
    fn a_trade_counts_against_the_account_before_it_opened() {
        let times = days(4); // 2024-01-01 .. 2024-01-04
        let equity = [1_000.0, 2_000.0, 2_000.0, 2_200.0];
        let r = trade_returns(
            1_000.0,
            &times,
            &equity,
            &[trade("2024-01-01", 100.0), trade("2024-01-03", 200.0)],
        );
        // Opened on the first day: against the capital. On the third day:
        // against the second day's close.
        assert_eq!(r, [0.1, 0.1]);
        let mut taxed = trade("2024-01-03", 200.0);
        taxed.tax = 40.0;
        assert_eq!(trade_returns(1_000.0, &times, &equity, &[taxed]), [0.08]);
    }

    #[test]
    fn more_trials_deflate_more() {
        let curve: Vec<f64> = (0..300)
            .map(|i| 100.0 * (1.0 + 0.001 * i as f64 + 0.01 * (i as f64).sin()))
            .collect();
        let one = sharpe_test(&curve, &[0.05], 252.0).unwrap();
        assert_eq!(one.trials, 1);
        assert_eq!(one.deflated_sharpe, one.probabilistic_sharpe);
        let many = sharpe_test(&curve, &[0.05, 0.02, -0.01, 0.08, 0.0, 0.03], 252.0).unwrap();
        assert_eq!(many.trials, 6);
        assert!(many.deflated_sharpe < many.probabilistic_sharpe);
        assert!(many.expected_max_sharpe > 0.0);
    }
}
