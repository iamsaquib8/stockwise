//! How far a price has run: its distance from the 50-day average, counted in average daily ranges (ATR). A close
//! that is many ATRs above its average was bought late by everybody who buys it now.

use crate::indicators::{AtrState, SmaState};
use rust_decimal::prelude::ToPrimitive;
use stockwise_types::Bar;

/// The average that the distance is counted from, in bars.
pub const EXTENSION_AVERAGE: usize = 50;
/// The bars of the ATR that it is counted in.
pub const EXTENSION_ATR: usize = 14;

/// `(close - sma(50)) / atr(14)`, bar by bar.
#[derive(Debug, Clone)]
pub(crate) struct ExtensionState {
    average: SmaState,
    range: AtrState,
}

impl ExtensionState {
    pub(crate) fn new() -> Self {
        Self {
            average: SmaState::new(EXTENSION_AVERAGE),
            range: AtrState::new(EXTENSION_ATR),
        }
    }

    /// Take in a finished bar. `None` while too few were seen, and for a price that does not move.
    pub(crate) fn update(&mut self, high: f64, low: f64, close: f64) -> Option<f64> {
        let (average, range) = (
            self.average.update(close),
            self.range.update(high, low, close),
        );
        let extension = (close - average?) / range.filter(|range| *range > 0.0)?;
        extension.is_finite().then_some(extension)
    }
}

/// How many `atr(14)` the last close of `bars` is above `sma(50)`, below zero when it is under it. The bars are of one
/// symbol, sorted by time. `None` with fewer than 50 of them, and for a price that does not move.
#[must_use]
pub fn extension(bars: &[Bar]) -> Option<f64> {
    let mut state = ExtensionState::new();
    let mut last = None;
    for bar in bars {
        let price = |price: stockwise_types::Price| price.as_decimal().to_f64();
        last = state.update(price(bar.high)?, price(bar.low)?, price(bar.close)?);
    }
    last
}

/// An [`extension`] in words, such as `2.3 ATR above 50-day`.
#[must_use]
pub fn extension_text(extension: f64) -> String {
    let side = if extension < 0.0 { "below" } else { "above" };
    format!("{:.1} ATR {side} 50-day", extension.abs())
}
