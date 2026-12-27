//! Values of larger bars in a rule on smaller ones, such as `sma(30) on 1w` on daily bars.
//!
//! The larger bars are built here from the bars that the strategy sees. One of them counts only for bars that
//! begin after it is over: from Monday to the last session of a week, a rule sees the week before. So nothing
//! has to be known about holidays, no later day can change a decision, and `run` decides as a backtest does.

use super::{Indicator, Running, Sample};
use crate::calendar::{BarSize, trading_day, week_start};
use stockwise_bus::hours::{Hours, day_start_ns, session_day};
use stockwise_types::InstrumentId;

/// The trading day of a bar of size `base`, counted from 1970-01-01.
fn day_of(id: &InstrumentId, base: BarSize, open_ns: i64) -> i64 {
    if !base.is_intraday() {
        return trading_day(id, open_ns);
    }
    Hours::of(id).map_or_else(|| session_day(id, open_ns), |hours| hours.day(open_ns))
}

/// The bar that a rule is judged on, for the question which larger bars are over by then.
#[derive(Debug, Clone, Copy)]
pub(super) struct Now {
    /// See [`day_of`].
    day: i64,
    open_ns: i64,
    end_ns: i64,
}

impl Now {
    /// `base` is the size of the bar, for rules that look at larger ones. The others need no day.
    pub(super) fn new(id: &InstrumentId, bar: &Sample, base: Option<BarSize>) -> Self {
        Self {
            day: base.map_or(0, |base| day_of(id, base, bar.open_ns)),
            open_ns: bar.open_ns,
            end_ns: bar.end_ns,
        }
    }

    pub(super) const fn end_ns(self) -> i64 {
        self.end_ns
    }
}

/// Where a larger bar begins and ends in the calendar, whether or not there was trading on all of it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Place {
    /// The first day, the first one after it, and when that one begins. Until then there can be more trading,
    /// although a share in New Zealand has opened on its next day.
    Days { from: i64, to: i64, to_ns: i64 },
    /// Times within a session.
    Times { from_ns: i64, to_ns: i64 },
}

impl Place {
    /// The larger bar that a bar of `id` belongs to. `None` when it lies outside of the session, whose bars
    /// have no such prices either.
    fn of(id: &InstrumentId, size: BarSize, base: BarSize, open_ns: i64) -> Option<Self> {
        let hours = Hours::of(id).filter(|_| base.is_intraday());
        if size.is_intraday() {
            let (from_ns, to_ns) = hours?.part(open_ns, size.span_ns())?;
            return Some(Self::Times { from_ns, to_ns });
        }
        if let Some(hours) = hours {
            hours.part(open_ns, size.span_ns())?;
        }
        let day = day_of(id, base, open_ns);
        let (from, days) = if size == BarSize::WEEK {
            (week_start(id, day), 7)
        } else {
            (day, 1)
        };
        Some(Self::Days {
            from,
            to: from + days,
            to_ns: day_start_ns(id, from + days),
        })
    }

    fn begins(self) -> i64 {
        match self {
            Self::Days { from, .. } => from,
            Self::Times { from_ns, .. } => from_ns,
        }
    }

    /// Whether the bar at `now` begins after this.
    fn is_over(self, now: Now) -> bool {
        match self {
            Self::Days { to, to_ns, .. } => now.day >= to && now.end_ns >= to_ns,
            Self::Times { to_ns, .. } => now.open_ns >= to_ns,
        }
    }
}

/// A larger bar that is over, and the value of the indicator then.
#[derive(Debug, Clone, Copy)]
struct Finished {
    place: Place,
    /// When the last of its smaller bars ended.
    end_ns: i64,
    value: Option<f64>,
}

/// One indicator on the larger bars of one symbol.
pub(super) struct Larger {
    size: BarSize,
    base: BarSize,
    running: Running,
    name: &'static str,
    /// The larger bar that is not known to be over, as far as it was seen.
    open: Option<(Place, Sample)>,
    /// Where the newest one that is over began.
    closed: Option<i64>,
    /// The first one can lack its beginning, so it is left out.
    first: bool,
    finished: Vec<Finished>,
}

impl Larger {
    pub(super) fn new(indicator: &Indicator, size: BarSize, base: BarSize) -> Self {
        Self {
            size,
            base,
            running: Running::new(indicator),
            name: indicator.name,
            open: None,
            closed: None,
            first: true,
            finished: Vec::new(),
        }
    }

    /// Take in a finished smaller bar of `id`.
    pub(super) fn push(&mut self, id: &InstrumentId, bar: &Sample) {
        let Some(place) = Place::of(id, self.size, self.base, bar.open_ns) else {
            return;
        };
        if self.closed.is_some_and(|closed| place.begins() <= closed) {
            return;
        }
        if let Some((open, so_far)) = &mut self.open {
            if *open == place {
                so_far.add(bar);
                return;
            }
            if place.begins() < open.begins() {
                return;
            }
            self.close();
        }
        self.open = Some((place, bar.clone()));
    }

    fn close(&mut self) {
        let Some((place, bar)) = self.open.take() else {
            return;
        };
        self.closed = Some(place.begins());
        if std::mem::take(&mut self.first) {
            return;
        }
        let value = self.running.update(self.name, &bar);
        self.finished.push(Finished {
            place,
            end_ns: bar.end_ns,
            value,
        });
    }

    /// The value for the bar at `now`: that of the newest larger bar that was over before it began.
    pub(super) fn at(&mut self, now: Now) -> Option<f64> {
        if self
            .open
            .as_ref()
            .is_some_and(|(open, _)| open.is_over(now))
        {
            self.close();
        }
        // A daily bar of a file can last until the same time of the next day.
        let over = |f: &Finished| f.place.is_over(now) && f.end_ns <= now.end_ns;
        let count = self.finished.partition_point(over);
        self.finished[..count].last()?.value
    }

    /// The same for the traded symbol, whose bar at `now` is `bar`. Earlier values are not asked for again.
    pub(super) fn own(&mut self, id: &InstrumentId, bar: &Sample, now: Now) -> Option<f64> {
        let value = self.at(now);
        self.finished.drain(..self.finished.len().saturating_sub(1));
        self.push(id, bar);
        value
    }
}
