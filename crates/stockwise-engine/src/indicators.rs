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

/// Simple moving average over a fixed window where missing values poison the window until evicted.
#[derive(Debug, Clone)]
struct OptionalSma {
    period: usize,
    window: VecDeque<Option<f64>>,
    missing: usize,
}

impl OptionalSma {
    fn new(period: usize) -> Self {
        Self {
            period,
            window: VecDeque::with_capacity(period),
            missing: 0,
        }
    }

    fn update(&mut self, value: Option<f64>) -> Option<f64> {
        if self.period == 0 {
            return None;
        }
        let value = value.filter(|v| v.is_finite());
        if self.window.len() == self.period
            && let Some(oldest) = self.window.pop_front()
            && oldest.is_none()
        {
            self.missing -= 1;
        }
        if value.is_none() {
            self.missing += 1;
        }
        self.window.push_back(value);
        if self.window.len() == self.period && self.missing == 0 {
            let sum: f64 = self.window.iter().flatten().sum();
            let avg = sum / self.period as f64;
            avg.is_finite().then_some(avg)
        } else {
            None
        }
    }
}

/// Stochastic oscillator output value.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct StochasticValue {
    /// Simple average of the last `k` raw values (`%K`).
    pub k: f64,
    /// Simple average of the last `d` values of `%K` (`%D`).
    pub d: f64,
}

/// Streaming Stochastic oscillator updater including the current bar.
#[derive(Debug, Clone)]
pub struct StochasticState {
    n: usize,
    seen: usize,
    last_bad: Option<usize>,
    /// `(index, high)`, falling from front to back.
    highs: VecDeque<(usize, f64)>,
    /// `(index, low)`, rising from front to back.
    lows: VecDeque<(usize, f64)>,
    k_sma: OptionalSma,
    d_sma: OptionalSma,
}

impl StochasticState {
    /// Construct a Stochastic oscillator with lookback `n`, `%K` smoothing `k`, and `%D` smoothing `d`.
    #[must_use]
    pub fn new(n: usize, k: usize, d: usize) -> Self {
        Self {
            n,
            seen: 0,
            last_bad: None,
            highs: VecDeque::new(),
            lows: VecDeque::new(),
            k_sma: OptionalSma::new(k),
            d_sma: OptionalSma::new(d),
        }
    }

    /// Feed a new bar `(high, low, close)` and return `%K` and `%D` once warmed up.
    ///
    /// When the highest high equals the lowest low over the last `n` bars, the raw value is
    /// unknown, and any `%K` or `%D` average containing it is unknown too.
    pub fn update(&mut self, high: f64, low: f64, close: f64) -> Option<StochasticValue> {
        if self.n == 0 {
            return None;
        }
        let idx = self.seen;
        self.seen += 1;
        let raw = if high.is_finite() && low.is_finite() && close.is_finite() {
            while self.highs.back().is_some_and(|(_, v)| *v <= high) {
                self.highs.pop_back();
            }
            self.highs.push_back((idx, high));
            while self.lows.back().is_some_and(|(_, v)| *v >= low) {
                self.lows.pop_back();
            }
            self.lows.push_back((idx, low));
            while self
                .highs
                .front()
                .is_some_and(|(i, _)| i + self.n < self.seen)
            {
                self.highs.pop_front();
            }
            while self
                .lows
                .front()
                .is_some_and(|(i, _)| i + self.n < self.seen)
            {
                self.lows.pop_front();
            }
            let clean = self.last_bad.is_none_or(|b| b + self.n < self.seen);
            if self.seen >= self.n
                && clean
                && let (Some(&(_, hh)), Some(&(_, ll))) = (self.highs.front(), self.lows.front())
                && hh != ll
            {
                let r = 100.0 * (close - ll) / (hh - ll);
                r.is_finite().then_some(r)
            } else {
                None
            }
        } else {
            self.last_bad = Some(idx);
            while self
                .highs
                .front()
                .is_some_and(|(i, _)| i + self.n < self.seen)
            {
                self.highs.pop_front();
            }
            while self
                .lows
                .front()
                .is_some_and(|(i, _)| i + self.n < self.seen)
            {
                self.lows.pop_front();
            }
            None
        };
        let k = self.k_sma.update(raw);
        let d = self.d_sma.update(k);
        Some(StochasticValue { k: k?, d: d? })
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

    #[test]
    fn stochastic_matches_hand_calculation_and_poisons_unknowns() {
        // n=3, k=2, d=2 (high, low, close):
        // Bar 0: (12, 10, 11) -> warmup
        // Bar 1: (14, 10, 12) -> warmup
        // Bar 2: (15, 11, 14) -> HH=15, LL=10 -> raw = 100*(14-10)/(15-10) = 80.0
        // Bar 3: (18, 10, 12) -> HH=18, LL=10 -> raw = 100*(12-10)/(18-10) = 25.0
        //        k = (80.0 + 25.0) / 2 = 52.5, d = None
        // Bar 4: (20, 12, 18) -> HH=20, LL=10 -> raw = 100*(18-10)/(20-10) = 80.0
        //        k = (25.0 + 80.0) / 2 = 52.5, d = (52.5 + 52.5) / 2 = 52.5
        // Bar 5: (20, 10, 10) -> HH=20, LL=10 -> raw = 100*(10-10)/(20-10) = 0.0
        //        k = (80.0 + 0.0) / 2 = 40.0, d = (52.5 + 40.0) / 2 = 46.25
        // Bar 6: (20, 12, 20) -> HH=20, LL=10 -> raw = 100*(20-10)/(20-10) = 100.0
        //        k = (0.0 + 100.0) / 2 = 50.0, d = (40.0 + 50.0) / 2 = 45.0
        // Bar 7: (16, 12, 15) -> HH=20, LL=10 -> raw = 100*(15-10)/(20-10) = 50.0
        //        k = (100.0 + 50.0) / 2 = 75.0, d = (50.0 + 75.0) / 2 = 62.5
        let bars = [
            (12.0, 10.0, 11.0),
            (14.0, 10.0, 12.0),
            (15.0, 11.0, 14.0),
            (18.0, 10.0, 12.0),
            (20.0, 12.0, 18.0),
            (20.0, 10.0, 10.0),
            (20.0, 12.0, 20.0),
            (16.0, 12.0, 15.0),
        ];
        let mut kd = StochasticState::new(3, 2, 2);
        let mut k_only = StochasticState::new(3, 2, 1);
        let expected_k = [
            None,
            None,
            None,
            Some(52.5),
            Some(52.5),
            Some(40.0),
            Some(50.0),
            Some(75.0),
        ];
        let expected_d = [
            None,
            None,
            None,
            None,
            Some(52.5),
            Some(46.25),
            Some(45.0),
            Some(62.5),
        ];
        for (i, &(h, l, c)) in bars.iter().enumerate() {
            assert_eq!(k_only.update(h, l, c).map(|v| v.k), expected_k[i], "k[{i}]");
            assert_eq!(kd.update(h, l, c).map(|v| v.d), expected_d[i], "d[{i}]");
        }

        // k > n: n=2, k=3, d=1 warms up on bar n + k - 1 = 4 (index 3).
        // Bar 0: (10, 8, 9)
        // Bar 1: (12, 8, 10) -> HH=12, LL=8 -> raw = 100*(10-8)/(12-8) = 50.0
        // Bar 2: (12, 10, 12) -> HH=12, LL=8 -> raw = 100*(12-8)/(12-8) = 100.0
        // Bar 3: (14, 10, 10) -> HH=14, LL=10 -> raw = 100*(10-10)/(14-10) = 0.0
        //        k = (50 + 100 + 0) / 3 = 50.0
        let mut kn = StochasticState::new(2, 3, 1);
        assert_eq!(kn.update(10.0, 8.0, 9.0), None);
        assert_eq!(kn.update(12.0, 8.0, 10.0), None);
        assert_eq!(kn.update(12.0, 10.0, 12.0), None);
        assert_eq!(kn.update(14.0, 10.0, 10.0).unwrap().k, 50.0);

        // HH == LL on bar 5 poisons k on bars 5 & 6 and d on bars 5, 6 & 7.
        // Bar 6: HH=18, LL=14, close=15 -> raw=25.0, k window [None, 25.0] -> None
        // Bar 7: HH=18, LL=14, close=18 -> raw=100.0, k=(25+100)/2=62.5, d window [None, 62.5] -> None
        // Bar 8: HH=20, LL=16, close=16 -> raw=0.0, k=(100+0)/2=50.0, d=(62.5+50)/2=56.25
        let flat = [
            (10.0, 10.0, 10.0),
            (10.0, 10.0, 10.0),
            (14.0, 10.0, 12.0),
            (14.0, 12.0, 14.0),
            (14.0, 14.0, 14.0),
            (14.0, 14.0, 14.0),
            (18.0, 14.0, 15.0),
            (18.0, 16.0, 18.0),
            (20.0, 16.0, 16.0),
        ];
        let mut s = StochasticState::new(2, 2, 2);
        let got: Vec<Option<f64>> = flat
            .iter()
            .map(|&(h, l, c)| s.update(h, l, c).map(|v| v.d))
            .collect();
        assert_eq!(
            got,
            vec![
                None,
                None,
                None,
                None,
                Some(87.5),
                None,
                None,
                None,
                Some(56.25),
            ]
        );

        // Non-finite bar poisons the n-bar range window, then recovers.
        let mut nf = StochasticState::new(2, 1, 1);
        assert_eq!(nf.update(f64::NAN, 10.0, 10.0), None);
        assert_eq!(nf.update(14.0, 10.0, 12.0), None);
        // Bar 2: window is bars 1 & 2 -> HH=14, LL=10, close=14 -> raw = 100.0
        assert_eq!(nf.update(14.0, 12.0, 14.0).unwrap().k, 100.0);

        // Zero period always returns None.
        assert_eq!(StochasticState::new(0, 1, 1).update(12.0, 10.0, 11.0), None);
        assert_eq!(StochasticState::new(1, 0, 1).update(12.0, 10.0, 11.0), None);
        assert_eq!(StochasticState::new(1, 1, 0).update(12.0, 10.0, 11.0), None);
    }

    #[test]
    fn stochastic_k_is_exact_zero_after_three_low_closes() {
        let mut state = StochasticState::new(14, 3, 1);
        for i in 0..50_u32 {
            let base = 100.0 + f64::from((i * 37 + 13) % 101) / 4.0;
            state.update(
                base + 1.25,
                base - 0.75,
                base + f64::from((i + 1) % 5) / 4.0 - 0.5,
            );
        }
        let mut last = None;
        for low in [80.0, 79.0, 78.0] {
            last = state.update(90.0, low, low);
        }
        assert_eq!(last.unwrap().k, 0.0);
    }
}
