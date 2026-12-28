//! Prices of the symbols that strategy rules look at without trading them: which ones a test needs, and
//! what the user should know about them. The command and the AI server load the bars themselves.

use crate::TimeFrame;
use crate::history::{DAY_NS, session_date};
use anyhow::{Result, bail};
use stockwise_engine::{TomlStrategySpec, lead_bars};
use stockwise_types::{Bar, InstrumentId, MarketEvent};

/// A symbol whose last bar is older than this at the end of a test has stopped or is not up to date.
const OLD_NS: i64 = 10 * DAY_NS;

/// The symbol as it is written in the rules.
pub fn name(id: &InstrumentId) -> String {
    id.to_string().trim_start_matches("AUTO:").to_string()
}

/// What to tell the person when a symbol has no prices.
pub fn no_prices_text(id: &InstrumentId) -> String {
    format!("no prices for {}, which the rules look at", name(id))
}

/// The bars that the rules of a strategy need of each other symbol.
#[derive(Debug, Clone, Copy)]
pub struct Needed {
    /// Open of the first tested bar.
    pub from: i64,
    /// End of the last tested bar.
    pub end: i64,
    /// How long before `from` to start loading, so that the indicators are ready.
    pub lead_ns: i64,
    warmup: usize,
    frame: TimeFrame,
}

/// A symbol that the rules look at has too short a history for bars of this size.
#[derive(Debug, thiserror::Error)]
#[error(
    "the rules need {needed} {size} bars of {symbol} from before the test, and its prices give {ready}"
)]
pub struct TooFewBars {
    pub needed: usize,
    /// Such as "weekly".
    pub size: &'static str,
    pub symbol: String,
    pub ready: usize,
}

impl Needed {
    /// What the rules of `spec` need for a test over `events`, or `None` without bars to test.
    pub fn new(
        spec: &TomlStrategySpec,
        frame: impl Into<TimeFrame>,
        events: &[MarketEvent],
    ) -> Option<Self> {
        let frame = frame.into();
        let opens = events.iter().filter_map(|event| match event {
            MarketEvent::Bar(bar) => Some(bar.open_ts_ns),
            _ => None,
        });
        let warmup = spec.reference_warmup_bars();
        Some(Self {
            from: opens.min()?,
            end: frame.last_of(events)?,
            lead_ns: frame.lead_ns(lead_bars(warmup)),
            warmup,
            frame,
        })
    }

    /// What the user should know about the loaded `bars` of `id`. Fails when there are none.
    pub fn check(&self, id: &InstrumentId, bars: &[Bar]) -> Result<Vec<String>> {
        let Some(last) = bars.last() else {
            bail!(no_prices_text(id));
        };
        let (warmup, mut warnings) = (self.warmup, Vec::new());
        let ready = bars.iter().filter(|b| b.close_ts_ns < self.from).count();
        if ready < warmup && self.frame.is_built() {
            return Err(TooFewBars {
                needed: warmup,
                size: self.frame.adjective(),
                symbol: name(id),
                ready,
            }
            .into());
        }
        if ready < warmup {
            warnings.push(format!(
                "the rules need {warmup} bars of {} and it has {ready} from before the test, so \
                 conditions on it are false at first",
                name(id)
            ));
        }
        if self.end - last.close_ts_ns > OLD_NS {
            warnings.push(format!(
                "the last price of {} is from {}, and the rules use it until the end of the test",
                name(id),
                session_date(id, last.open_ts_ns)
            ));
        }
        Ok(warnings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stockwise_types::Price;
    use stockwise_vault::SegmentKind;

    fn bar(symbol: &str, day: i64) -> Bar {
        let price = Price::try_new(rust_decimal::Decimal::ONE_HUNDRED).unwrap();
        Bar {
            instrument: symbol.parse().unwrap(),
            open_ts_ns: day * DAY_NS,
            close_ts_ns: day * DAY_NS + DAY_NS / 4,
            open: price,
            high: price,
            low: price,
            close: price,
            volume: rust_decimal::Decimal::ONE,
        }
    }

    #[test]
    fn few_earlier_bars_and_prices_that_end_early_are_named() {
        let spec: TomlStrategySpec = serde_json::from_value(serde_json::json!({
            "name": "x",
            "kind": "rules",
            "order_qty": "1",
            "entry": ["close of ^NSEI > sma(5) of ^NSEI"],
            "exit": ["close < 1"],
        }))
        .unwrap();
        let tested: Vec<MarketEvent> = (100..=130)
            .map(|day| MarketEvent::Bar(bar("INFY.NS", day)))
            .collect();
        let needed = Needed::new(&spec, SegmentKind::Bars1d, &tested).unwrap();
        assert_eq!(needed.from, 100 * DAY_NS);
        assert_eq!(needed.end, 130 * DAY_NS + DAY_NS / 4);
        assert!(needed.lead_ns > 5 * DAY_NS);

        let index: InstrumentId = "^NSEI".parse().unwrap();
        let check = |days: std::ops::RangeInclusive<i64>| {
            let bars: Vec<Bar> = days.map(|day| bar("^NSEI", day)).collect();
            needed.check(&index, &bars)
        };
        assert!(check(95..=120).unwrap().is_empty());
        let few = check(96..=130).unwrap();
        assert_eq!(few.len(), 1);
        assert!(few[0].contains("need 5 bars of ^NSEI and it has 4"));
        let early = check(95..=119).unwrap();
        assert_eq!(early.len(), 1);
        assert!(early[0].contains("the last price of ^NSEI is from 1970-04-30"));
        let none = needed.check(&index, &[]).unwrap_err().to_string();
        assert_eq!(none, "no prices for ^NSEI, which the rules look at");
        assert!(Needed::new(&spec, SegmentKind::Bars1d, &[]).is_none());
    }
}
