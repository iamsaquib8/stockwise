//! What rules know of symbols they only look at, such as `sma(200) of ^NSEI`.
//!
//! Every value is kept with the time its bar ended, and is looked up by the time a bar of the traded
//! symbol ended. So a bar counts from its end on, whatever its date says: when Tokyo closes, New York's
//! bar of the same date is still to come.

use super::{Indicator, Larger, Now, Rules, Running, Sample};
use stockwise_types::{Bar, MarketEvent};

/// One indicator of another symbol.
struct Series {
    indicator: Indicator,
    /// When the last bar ended.
    last_ns: Option<i64>,
    values: Values,
}

enum Values {
    /// When each bar ended, and the value then.
    Each(Running, Vec<(i64, Option<f64>)>),
    /// Of larger bars.
    Larger(Box<Larger>),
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
                values: match indicator.on {
                    Some(size) => {
                        Values::Larger(Box::new(Larger::new(indicator, size, rules.base())))
                    }
                    None => Values::Each(Running::new(indicator), Vec::new()),
                },
                indicator: indicator.clone(),
                last_ns: None,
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
            if series.indicator.of.as_ref() != Some(&bar.instrument)
                || series.last_ns >= Some(sample.end_ns)
            {
                continue;
            }
            series.last_ns = Some(sample.end_ns);
            match &mut series.values {
                Values::Each(running, values) => {
                    let value = running.update(series.indicator.name, &sample);
                    values.push((sample.end_ns, value));
                }
                Values::Larger(larger) => larger.push(&bar.instrument, &sample),
            }
        }
    }

    /// The value of an indicator at the end of the bar at `now`: that of the last bar which had ended by then.
    pub(super) fn at(&mut self, indicator: usize, now: Now) -> Option<f64> {
        match &mut self.series.get_mut(indicator)?.as_mut()?.values {
            Values::Each(_, values) => {
                let ended = values.partition_point(|(end_ns, _)| *end_ns <= now.end_ns());
                values[..ended].last()?.1
            }
            Values::Larger(larger) => larger.at(now),
        }
    }
}
