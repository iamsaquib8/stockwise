//! Stateful O(1) incremental streaming technical indicators.
//!
//! All indicators use `f64` for statistical computation and return `None` during warmup
//! or when fed non-finite inputs.

use std::collections::VecDeque;

/// Simple Moving Average (SMA) streaming updater.
#[derive(Debug, Clone)]
pub struct SmaState {
    period: usize,
    window: VecDeque<f64>,
    sum: f64,
}

impl SmaState {
    /// Construct a new SMA state with the given lookback `period`.
    #[must_use]
    pub fn new(period: usize) -> Self {
        Self {
            period,
            window: VecDeque::with_capacity(period),
            sum: 0.0,
        }
    }

    /// Feed a new observation and return the current SMA once `period` samples are collected.
    pub fn update(&mut self, value: f64) -> Option<f64> {
        if self.period == 0 || !value.is_finite() {
            return None;
        }
        if self.window.len() == self.period
            && let Some(oldest) = self.window.pop_front()
        {
            self.sum -= oldest;
        }
        self.window.push_back(value);
        self.sum += value;
        if self.window.len() == self.period {
            let avg = self.sum / self.period as f64;
            avg.is_finite().then_some(avg)
        } else {
            None
        }
    }

    /// Return the most recent SMA value if warmed up.
    #[must_use]
    pub fn value(&self) -> Option<f64> {
        if self.period == 0 || self.window.len() < self.period {
            None
        } else {
            let avg = self.sum / self.period as f64;
            avg.is_finite().then_some(avg)
        }
    }

    /// Returns `true` when the indicator has completed warmup.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.period > 0 && self.window.len() == self.period
    }
}

/// Exponential Moving Average (EMA) streaming updater seeded with the initial SMA.
#[derive(Debug, Clone)]
pub struct EmaState {
    period: usize,
    alpha: f64,
    warmup_count: usize,
    warmup_sum: f64,
    current: Option<f64>,
}

impl EmaState {
    /// Construct a new EMA state with smoothing factor `2 / (period + 1)`.
    #[must_use]
    pub fn new(period: usize) -> Self {
        let alpha = if period == 0 {
            0.0
        } else {
            2.0 / (period as f64 + 1.0)
        };
        Self {
            period,
            alpha,
            warmup_count: 0,
            warmup_sum: 0.0,
            current: None,
        }
    }

    /// Feed a new observation and return the updated EMA once warmed up.
    pub fn update(&mut self, value: f64) -> Option<f64> {
        if self.period == 0 || !value.is_finite() {
            return None;
        }
        match self.current {
            Some(prev) => {
                let next = self.alpha * value + (1.0 - self.alpha) * prev;
                if next.is_finite() {
                    self.current = Some(next);
                    Some(next)
                } else {
                    None
                }
            }
            None => {
                self.warmup_sum += value;
                self.warmup_count += 1;
                if self.warmup_count == self.period {
                    let seed = self.warmup_sum / self.period as f64;
                    if seed.is_finite() {
                        self.current = Some(seed);
                        Some(seed)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
        }
    }

    /// Return the most recent EMA value if warmed up.
    #[must_use]
    pub fn value(&self) -> Option<f64> {
        self.current
    }
}

/// Relative Strength Index (RSI) streaming updater using Wilder smoothing.
#[derive(Debug, Clone)]
pub struct RsiState {
    period: usize,
    prev_value: Option<f64>,
    warmup_changes: usize,
    gain_sum: f64,
    loss_sum: f64,
    avg_gain: Option<f64>,
    avg_loss: Option<f64>,
}

impl RsiState {
    /// Construct a new Wilder RSI state with the given `period`.
    #[must_use]
    pub fn new(period: usize) -> Self {
        Self {
            period,
            prev_value: None,
            warmup_changes: 0,
            gain_sum: 0.0,
            loss_sum: 0.0,
            avg_gain: None,
            avg_loss: None,
        }
    }

    /// Feed a new price observation and return RSI clamped to `[0.0, 100.0]` once warmed up.
    pub fn update(&mut self, value: f64) -> Option<f64> {
        if self.period == 0 || !value.is_finite() {
            return None;
        }
        let Some(prev) = self.prev_value else {
            self.prev_value = Some(value);
            return None;
        };
        self.prev_value = Some(value);

        let delta = value - prev;
        let gain = delta.max(0.0);
        let loss = (-delta).max(0.0);
        let p = self.period as f64;

        match (self.avg_gain, self.avg_loss) {
            (Some(ag), Some(al)) => {
                let next_gain = (ag * (p - 1.0) + gain) / p;
                let next_loss = (al * (p - 1.0) + loss) / p;
                self.avg_gain = Some(next_gain);
                self.avg_loss = Some(next_loss);
                Some(compute_rsi(next_gain, next_loss))
            }
            _ => {
                self.gain_sum += gain;
                self.loss_sum += loss;
                self.warmup_changes += 1;
                if self.warmup_changes == self.period {
                    let ag = self.gain_sum / p;
                    let al = self.loss_sum / p;
                    self.avg_gain = Some(ag);
                    self.avg_loss = Some(al);
                    Some(compute_rsi(ag, al))
                } else {
                    None
                }
            }
        }
    }
}

fn compute_rsi(avg_gain: f64, avg_loss: f64) -> f64 {
    if avg_loss == 0.0 && avg_gain == 0.0 {
        50.0
    } else if avg_loss == 0.0 {
        100.0
    } else {
        let rs = avg_gain / avg_loss;
        (100.0 - 100.0 / (1.0 + rs)).clamp(0.0, 100.0)
    }
}

/// Average True Range (ATR) streaming updater using Wilder smoothing.
#[derive(Debug, Clone)]
pub struct AtrState {
    period: usize,
    prev_close: Option<f64>,
    warmup_count: usize,
    tr_sum: f64,
    current: Option<f64>,
}

impl AtrState {
    /// Construct a new Wilder ATR state with the given `period`.
    #[must_use]
    pub fn new(period: usize) -> Self {
        Self {
            period,
            prev_close: None,
            warmup_count: 0,
            tr_sum: 0.0,
            current: None,
        }
    }

    /// Feed a new bar `(high, low, close)` and return the smoothed ATR once warmed up.
    pub fn update(&mut self, high: f64, low: f64, close: f64) -> Option<f64> {
        if self.period == 0 || !high.is_finite() || !low.is_finite() || !close.is_finite() {
            return None;
        }
        let tr = match self.prev_close {
            Some(prev) => (high - low)
                .abs()
                .max((high - prev).abs())
                .max((low - prev).abs()),
            None => (high - low).abs(),
        };
        self.prev_close = Some(close);

        let p = self.period as f64;
        match self.current {
            Some(prev_atr) => {
                let next = (prev_atr * (p - 1.0) + tr) / p;
                if next.is_finite() {
                    self.current = Some(next);
                    Some(next)
                } else {
                    None
                }
            }
            None => {
                self.tr_sum += tr;
                self.warmup_count += 1;
                if self.warmup_count == self.period {
                    let seed = self.tr_sum / p;
                    if seed.is_finite() {
                        self.current = Some(seed);
                        Some(seed)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
        }
    }

    /// Return the most recent ATR value if warmed up.
    #[must_use]
    pub fn value(&self) -> Option<f64> {
        self.current
    }
}

/// Cumulative Volume-Weighted Average Price (VWAP) streaming updater.
#[derive(Debug, Clone, Default)]
pub struct VwapState {
    cum_pv: f64,
    cum_vol: f64,
}

impl VwapState {
    /// Construct a reset VWAP accumulator.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Accumulate a `(typical_price, volume)` observation and return current VWAP.
    pub fn update(&mut self, typical_price: f64, volume: f64) -> Option<f64> {
        if !typical_price.is_finite() || !volume.is_finite() || volume < 0.0 {
            return None;
        }
        self.cum_pv += typical_price * volume;
        self.cum_vol += volume;
        if self.cum_vol > 0.0 {
            let vwap = self.cum_pv / self.cum_vol;
            vwap.is_finite().then_some(vwap)
        } else {
            None
        }
    }

    /// Reset cumulative price-volume and volume accumulators (e.g. at session open).
    pub fn reset(&mut self) {
        self.cum_pv = 0.0;
        self.cum_vol = 0.0;
    }

    /// Return the current VWAP value, if positive volume has been accumulated.
    #[must_use]
    pub fn value(&self) -> Option<f64> {
        if self.cum_vol > 0.0 {
            let vwap = self.cum_pv / self.cum_vol;
            vwap.is_finite().then_some(vwap)
        } else {
            None
        }
    }
}

/// Bollinger Bands output value.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BollingerBands {
    /// Simple moving average middle band.
    pub middle: f64,
    /// Upper band (`middle + std_mult * std_dev`).
    pub upper: f64,
    /// Lower band (`middle - std_mult * std_dev`).
    pub lower: f64,
}

/// Streaming Bollinger Bands updater using population standard deviation.
#[derive(Debug, Clone)]
pub struct BollingerState {
    period: usize,
    std_mult: f64,
    window: VecDeque<f64>,
    sum: f64,
    sum_sq: f64,
}

impl BollingerState {
    /// Construct a new Bollinger Bands state with `period` and standard-deviation multiplier `std_mult`.
    #[must_use]
    pub fn new(period: usize, std_mult: f64) -> Self {
        Self {
            period,
            std_mult,
            window: VecDeque::with_capacity(period),
            sum: 0.0,
            sum_sq: 0.0,
        }
    }

    /// Feed a new observation and return [`BollingerBands`] once warmed up.
    pub fn update(&mut self, value: f64) -> Option<BollingerBands> {
        if self.period == 0 || !value.is_finite() || !self.std_mult.is_finite() {
            return None;
        }
        if self.window.len() == self.period
            && let Some(oldest) = self.window.pop_front()
        {
            self.sum -= oldest;
            self.sum_sq -= oldest * oldest;
        }
        self.window.push_back(value);
        self.sum += value;
        self.sum_sq += value * value;
        if self.window.len() == self.period {
            let n = self.period as f64;
            let mean = self.sum / n;
            let var = (self.sum_sq / n - mean * mean).max(0.0);
            let std_dev = var.sqrt();
            let bands = BollingerBands {
                middle: mean,
                upper: mean + self.std_mult * std_dev,
                lower: mean - self.std_mult * std_dev,
            };
            (bands.middle.is_finite() && bands.upper.is_finite() && bands.lower.is_finite())
                .then_some(bands)
        } else {
            None
        }
    }
}

/// Moving Average Convergence Divergence (MACD) output value.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MacdValue {
    /// Fast EMA minus slow EMA.
    pub macd: f64,
    /// EMA of the MACD line.
    pub signal: f64,
    /// Histogram (`macd - signal`).
    pub histogram: f64,
}

/// Streaming MACD updater.
#[derive(Debug, Clone)]
pub struct MacdState {
    fast: EmaState,
    slow: EmaState,
    signal: EmaState,
}

impl MacdState {
    /// Construct a new MACD state with `(fast, slow, signal)` EMA periods.
    #[must_use]
    pub fn new(fast: usize, slow: usize, signal: usize) -> Self {
        Self {
            fast: EmaState::new(fast),
            slow: EmaState::new(slow),
            signal: EmaState::new(signal),
        }
    }

    /// Feed a new observation and return [`MacdValue`] once fast, slow, and signal EMAs are ready.
    pub fn update(&mut self, value: f64) -> Option<MacdValue> {
        let fast_val = self.fast.update(value);
        let slow_val = self.slow.update(value);
        let (Some(f), Some(s)) = (fast_val, slow_val) else {
            return None;
        };
        let macd = f - s;
        let sig = self.signal.update(macd)?;
        let out = MacdValue {
            macd,
            signal: sig,
            histogram: macd - sig,
        };
        (out.macd.is_finite() && out.signal.is_finite() && out.histogram.is_finite()).then_some(out)
    }
}

/// Highest or lowest value of the `period` observations before the current one.
#[derive(Debug, Clone)]
pub struct PriorExtremeState {
    period: usize,
    /// `1.0` to track the highest value, `-1.0` for the lowest.
    sign: f64,
    seen: usize,
    /// `(index, sign * value)`, falling from front to back, so the front is the extreme.
    window: VecDeque<(usize, f64)>,
}

impl PriorExtremeState {
    /// Track the highest of the last `period` observations.
    #[must_use]
    pub fn highest(period: usize) -> Self {
        Self {
            period,
            sign: 1.0,
            seen: 0,
            window: VecDeque::new(),
        }
    }

    /// Track the lowest of the last `period` observations.
    #[must_use]
    pub fn lowest(period: usize) -> Self {
        Self {
            sign: -1.0,
            ..Self::highest(period)
        }
    }

    /// Return the extreme of the `period` observations before `value`, then take `value` in.
    pub fn update(&mut self, value: f64) -> Option<f64> {
        if self.period == 0 || !value.is_finite() {
            return None;
        }
        let prior = (self.seen >= self.period)
            .then(|| self.window.front().map(|(_, v)| v * self.sign))
            .flatten();
        let signed = value * self.sign;
        while self.window.back().is_some_and(|(_, v)| *v <= signed) {
            self.window.pop_back();
        }
        self.window.push_back((self.seen, signed));
        self.seen += 1;
        while self
            .window
            .front()
            .is_some_and(|(i, _)| i + self.period < self.seen)
        {
            self.window.pop_front();
        }
        prior
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sma_warms_up_and_slides_window() {
        let mut sma = SmaState::new(3);
        assert_eq!(sma.update(10.0), None);
        assert_eq!(sma.update(20.0), None);
        assert!((sma.update(30.0).unwrap() - 20.0).abs() < 1e-12);
        assert!((sma.update(40.0).unwrap() - 30.0).abs() < 1e-12);
        assert_eq!(sma.update(f64::NAN), None);
    }

    #[test]
    fn ema_seeds_from_sma_and_smooths() {
        let mut ema = EmaState::new(3);
        assert_eq!(ema.update(2.0), None);
        assert_eq!(ema.update(4.0), None);
        assert!((ema.update(6.0).unwrap() - 4.0).abs() < 1e-12);
        // alpha = 2 / (3 + 1) = 0.5 -> 0.5 * 10 + 0.5 * 4 = 7.0
        assert!((ema.update(10.0).unwrap() - 7.0).abs() < 1e-12);
    }

    #[test]
    fn rsi_wilder_handles_uptrend_downtrend_and_flat() {
        let mut up = RsiState::new(3);
        assert_eq!(up.update(10.0), None);
        assert_eq!(up.update(11.0), None);
        assert_eq!(up.update(12.0), None);
        assert!((up.update(13.0).unwrap() - 100.0).abs() < 1e-12);

        let mut down = RsiState::new(3);
        assert_eq!(down.update(13.0), None);
        assert_eq!(down.update(12.0), None);
        assert_eq!(down.update(11.0), None);
        assert!((down.update(10.0).unwrap() - 0.0).abs() < 1e-12);

        let mut flat = RsiState::new(3);
        for _ in 0..4 {
            let _ = flat.update(50.0);
        }
        assert!((flat.update(50.0).unwrap() - 50.0).abs() < 1e-12);

        // Mixed series exact Wilder calculation check:
        // prices: 100, 102 (+2), 101 (-1), 104 (+3) -> avg_gain=5/3, avg_loss=1/3 -> RS=5 -> RSI=83.333...
        let mut mixed = RsiState::new(3);
        assert_eq!(mixed.update(100.0), None);
        assert_eq!(mixed.update(102.0), None);
        assert_eq!(mixed.update(101.0), None);
        let r0 = mixed.update(104.0).unwrap();
        assert!((r0 - (100.0 - 100.0 / 6.0)).abs() < 1e-10);
        // next: 103 (-1) -> ag = (5/3 * 2 + 0)/3 = 10/9, al = (1/3 * 2 + 1)/3 = 5/9 -> RS = 2 -> RSI = 66.666...
        let r1 = mixed.update(103.0).unwrap();
        assert!((r1 - (100.0 - 100.0 / 3.0)).abs() < 1e-10);
    }

    #[test]
    fn atr_wilder_computes_true_range_and_smooths() {
        let mut atr = AtrState::new(2);
        // bar 1: tr = 12 - 10 = 2
        assert_eq!(atr.update(12.0, 10.0, 11.0), None);
        // bar 2: prev_close=11, tr = max(14-12, |14-11|, |12-11|) = 3 -> seed ATR = 2.5
        assert!((atr.update(14.0, 12.0, 13.0).unwrap() - 2.5).abs() < 1e-12);
        // bar 3: prev_close=13, tr = max(15-9, |15-13|, |9-13|) = 6 -> (2.5*1 + 6)/2 = 4.25
        assert!((atr.update(15.0, 9.0, 10.0).unwrap() - 4.25).abs() < 1e-12);
    }

    #[test]
    fn vwap_accumulates_and_resets() {
        let mut vwap = VwapState::new();
        assert_eq!(vwap.update(100.0, 0.0), None);
        assert!((vwap.update(100.0, 10.0).unwrap() - 100.0).abs() < 1e-12);
        assert!((vwap.update(110.0, 10.0).unwrap() - 105.0).abs() < 1e-12);
        assert_eq!(vwap.update(120.0, -5.0), None);
        vwap.reset();
        assert_eq!(vwap.value(), None);
        assert!((vwap.update(200.0, 5.0).unwrap() - 200.0).abs() < 1e-12);
    }

    #[test]
    fn bollinger_bands_symmetric_and_constant_series() {
        let mut bb = BollingerState::new(4, 2.0);
        assert_eq!(bb.update(10.0), None);
        assert_eq!(bb.update(10.0), None);
        assert_eq!(bb.update(10.0), None);
        let b = bb.update(10.0).unwrap();
        assert!((b.middle - 10.0).abs() < 1e-12);
        assert!((b.upper - 10.0).abs() < 1e-12);
        assert!((b.lower - 10.0).abs() < 1e-12);

        // Window becomes [10, 10, 10, 14] -> mean=11, var = (3*1 + 9)/4 = 3, std = sqrt(3)
        let b2 = bb.update(14.0).unwrap();
        assert!((b2.middle - 11.0).abs() < 1e-12);
        assert!((b2.upper - (11.0 + 2.0 * 3.0_f64.sqrt())).abs() < 1e-12);
        assert!((b2.lower - (11.0 - 2.0 * 3.0_f64.sqrt())).abs() < 1e-12);
    }

    #[test]
    fn macd_warms_up_and_reports_histogram() {
        let mut macd = MacdState::new(2, 4, 2);
        // Needs 4 bars for slow EMA, then 2 MACD points for signal EMA -> first output on bar 5
        for i in 1..=4 {
            assert_eq!(macd.update(i as f64 * 10.0), None);
        }
        let m = macd.update(50.0).unwrap();
        assert!((m.histogram - (m.macd - m.signal)).abs() < 1e-12);
        assert!(m.macd > 0.0);
    }

    #[test]
    fn prior_extremes_leave_out_the_current_value_and_match_a_plain_scan() {
        let values = [
            5.0, 3.0, 4.0, 9.0, 1.0, 1.0, 2.0, 8.0, 7.0, 6.0, 5.0, 4.0, 10.0,
        ];
        for period in 1..=5 {
            let mut high = PriorExtremeState::highest(period);
            let mut low = PriorExtremeState::lowest(period);
            for (i, v) in values.iter().enumerate() {
                let prior = i.checked_sub(period).map(|from| &values[from..i]);
                let max = prior.map(|w| w.iter().copied().fold(f64::MIN, f64::max));
                let min = prior.map(|w| w.iter().copied().fold(f64::MAX, f64::min));
                assert_eq!(
                    (high.update(*v), low.update(*v)),
                    (max, min),
                    "{period} {i}"
                );
            }
        }
    }
}
