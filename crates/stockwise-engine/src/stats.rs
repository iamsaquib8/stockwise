//! Quantitative statistical reliability metrics (PSR, DSR, normal CDF/PPF).
//!
//! References:
//! - D. H. Bailey and M. López de Prado, "The Sharpe Ratio Efficient Frontier",
//!   Journal of Risk 15(2), 2012 (PSR).
//! - D. H. Bailey and M. López de Prado, "The Deflated Sharpe Ratio",
//!   Journal of Portfolio Management 40(5), 2014 (DSR).

/// Euler-Mascheroni constant γ.
const EULER_GAMMA: f64 = std::f64::consts::EULER_GAMMA;

/// Standard normal CDF Φ(x): Hart's (1968) rational approximation (~1e-14 accuracy),
/// as given by G. West, "Better approximations to cumulative normal functions",
/// Wilmott Magazine, 2005.
#[must_use]
pub fn norm_cdf(x: f64) -> f64 {
    if x.is_nan() {
        return f64::NAN;
    }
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

/// Inverse standard normal CDF Φ⁻¹(p): Acklam's rational approximation
/// (relative error below 1.2e-9), refined by one Halley step.
#[must_use]
pub fn norm_ppf(p: f64) -> f64 {
    if p.is_nan() {
        return f64::NAN;
    }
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
    if !x.is_finite() || x.abs() > 37.0 {
        return x;
    }
    let e = norm_cdf(x) - p;
    let u = e * (2.0 * std::f64::consts::PI).sqrt() * (x * x / 2.0).exp();
    if !u.is_finite() {
        return x;
    }
    let denom = 1.0 + x * u / 2.0;
    if !denom.is_finite() || denom == 0.0 {
        return x;
    }
    x - u / denom
}

/// Expected maximum Sharpe ratio across `n_trials` unskilled trials with cross-trial standard
/// deviation `sr_std_across_trials`.
#[must_use]
pub fn expected_max_sharpe(n_trials: usize, sr_std_across_trials: f64) -> f64 {
    if n_trials < 2 || !sr_std_across_trials.is_finite() || sr_std_across_trials <= 0.0 {
        return 0.0;
    }
    let n = n_trials as f64;
    // Use normal symmetry `-norm_ppf(1/x)` to avoid precision loss in `1.0 - 1.0 / x` for large n.
    sr_std_across_trials
        * ((1.0 - EULER_GAMMA) * -norm_ppf(1.0 / n)
            + EULER_GAMMA * -norm_ppf(1.0 / (n * std::f64::consts::E)))
}

/// Probabilistic Sharpe Ratio: `P(true SR > benchmark_sr)`, clamped to `[0.0, 1.0]`.
///
/// `kurt` is **raw Pearson kurtosis** (normal distribution = `3.0`, not excess kurtosis `0.0`).
/// Returns `None` when `n_obs < 3`, inputs are non-finite, or the variance denominator is `<= 0`.
#[must_use]
pub fn probabilistic_sharpe(
    observed_sr: f64,
    benchmark_sr: f64,
    n_obs: usize,
    skew: f64,
    kurt: f64,
) -> Option<f64> {
    if n_obs < 3
        || !observed_sr.is_finite()
        || !benchmark_sr.is_finite()
        || !skew.is_finite()
        || !kurt.is_finite()
    {
        return None;
    }
    let var = 1.0 - skew * observed_sr + (kurt - 1.0) / 4.0 * observed_sr * observed_sr;
    if !var.is_finite() || var <= 0.0 {
        return None;
    }
    let z = (observed_sr - benchmark_sr) * ((n_obs - 1) as f64).sqrt() / var.sqrt();
    if !z.is_finite() {
        return None;
    }
    Some(norm_cdf(z).clamp(0.0, 1.0))
}

/// Deflated Sharpe Ratio: PSR against the expected maximum Sharpe across `n_trials` parameter
/// sets with standard deviation `sr_std_across_trials`, clamped to `[0.0, 1.0]`.
///
/// `kurt` is **raw Pearson kurtosis** (normal distribution = `3.0`, not excess kurtosis `0.0`).
/// Returns `None` when `n_obs < 3`, `n_trials == 0`, `sr_std_across_trials < 0`, or inputs are
/// non-finite / degenerate.
#[must_use]
pub fn deflated_sharpe(
    observed_sr: f64,
    sr_std_across_trials: f64,
    n_trials: usize,
    n_obs: usize,
    skew: f64,
    kurt: f64,
) -> Option<f64> {
    if n_obs < 3 || n_trials == 0 || !sr_std_across_trials.is_finite() || sr_std_across_trials < 0.0
    {
        return None;
    }
    let sr0 = expected_max_sharpe(n_trials, sr_std_across_trials);
    probabilistic_sharpe(observed_sr, sr0, n_obs, skew, kurt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn norm_cdf_and_ppf_roundtrip_high_precision() {
        assert!((norm_cdf(0.0) - 0.5).abs() < 1e-12);
        assert!((norm_cdf(norm_ppf(0.95)) - 0.95).abs() < 1e-9);
        assert!((norm_cdf(norm_ppf(0.975)) - 0.975).abs() < 1e-9);
        assert!((norm_cdf(norm_ppf(0.01)) - 0.01).abs() < 1e-9);
        assert!((norm_cdf(norm_ppf(0.9999)) - 0.9999).abs() < 1e-9);
        assert!(norm_ppf(0.0) == f64::NEG_INFINITY);
        assert!(norm_ppf(1.0) == f64::INFINITY);
        assert!(norm_ppf(f64::NAN).is_nan());
    }

    #[test]
    fn psr_and_dsr_guard_small_samples_and_clamp_to_unit_interval() {
        assert_eq!(probabilistic_sharpe(0.5, 0.0, 2, 0.0, 3.0), None);
        assert_eq!(deflated_sharpe(0.5, 0.1, 10, 2, 0.0, 3.0), None);
        assert_eq!(deflated_sharpe(0.5, 0.1, 0, 100, 0.0, 3.0), None);
        assert_eq!(deflated_sharpe(0.5, -0.1, 10, 100, 0.0, 3.0), None);

        let psr_extreme = probabilistic_sharpe(50.0, 0.0, 1000, 0.0, 3.0).unwrap();
        assert!((0.0..=1.0).contains(&psr_extreme));

        let dsr_single = deflated_sharpe(0.15, 0.2, 1, 252, 0.0, 3.0).unwrap();
        let psr_zero = probabilistic_sharpe(0.15, 0.0, 252, 0.0, 3.0).unwrap();
        assert_eq!(dsr_single, psr_zero);

        let dsr_many = deflated_sharpe(0.15, 0.2, 20, 252, 0.0, 3.0).unwrap();
        assert!((0.0..=1.0).contains(&dsr_many));
        assert!(dsr_many < dsr_single);

        // Degenerate kurtosis producing negative variance denominator returns None.
        assert_eq!(probabilistic_sharpe(1.0, 0.0, 100, 5.0, 0.0), None);
    }

    #[test]
    fn norm_ppf_extreme_tail_and_large_n_trials_stay_finite() {
        let extreme = norm_ppf(1e-310);
        assert!(extreme.is_finite() && extreme < -30.0);

        let sr0 = expected_max_sharpe(usize::MAX, 0.25);
        assert!(sr0.is_finite() && sr0 > 0.0);
    }
}
