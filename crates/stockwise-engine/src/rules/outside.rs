//! What rules know of symbols they only look at, such as `sma(200) of ^NSEI`.
//!
//! Every value is kept with the time its bar ended, and is looked up by the time a bar of the traded
//! symbol ended. So a bar counts from its end on, whatever its date says: when Tokyo closes, New York's
//! bar of the same date is still to come.

use super::{Indicator, Rules, Running, Sample};
use stockwise_types::{Bar, MarketEvent};

/// One indicator of another symbol.
struct Series {
    indicator: Indicator,
    running: Running,
    /// When each bar ended, and the value then.
    values: Vec<(i64, Option<f64>)>,
}

/// The values of all indicators that belong to another symbol.
#[derive(Default)]
pub(super) struct Outside {
    /// In the order of [`Rules::indicators`]; `None` for one of the traded symbol.
    series: Vec<Option<Series>>,
}

impl Outside {
    /// `bars` are in the order of time.
    pub(super) fn new(rules: &Rules, bars: &[Bar]) -> Self {
        let series = rules.indicators.iter().map(|indicator| {
            indicator.of.as_ref()?;
            Some(Series {
                running: Running::new(indicator),
                indicator: indicator.clone(),
                values: Vec::new(),
            })
        });
        let mut outside = Self {
            series: series.collect(),
        };
        bars.iter().for_each(|bar| outside.push(bar));
        outside
    }

    /// Take in a finished bar. One that is not newer than the last is known already.
    pub(super) fn push(&mut self, bar: &Bar) {
        let Some(sample) = Sample::of(&MarketEvent::Bar(bar.clone())) else {
            return;
        };
        for series in self.series.iter_mut().flatten() {
            let last = series.values.last().map(|(end, _)| *end);
            if series.indicator.of.as_ref() == Some(&bar.instrument) && last < Some(sample.end_ns) {
                let value = series.running.update(series.indicator.name, &sample);
                series.values.push((sample.end_ns, value));
            }
        }
    }

    /// The value of an indicator at `now_ns`: that of the last bar which had ended by then.
    pub(super) fn at(&self, indicator: usize, now_ns: i64) -> Option<f64> {
        let values = &self.series.get(indicator)?.as_ref()?.values;
        let ended = values.partition_point(|(end_ns, _)| *end_ns <= now_ns);
        values[..ended].last()?.1
    }
}
