//! The bar sizes of a test. Only one-minute and daily bars are saved. The sizes between them are built
//! from the minutes and weekly bars from the days, each time they are needed, so that a split or a
//! correction reaches all of them.
//!
//! - Bars of 5, 15 and 30 minutes and of an hour begin with the regular session of the exchange. The last
//!   one of a day can be shorter. Prices from outside of the session are left out.
//! - A week of shares ends with Friday, or with the last day before it that had trading. One of coins ends
//!   on Sunday in UTC.
//! - A bar is only built once it is over and all of it is there.

use crate::history::{DAY_NS, Note, Reporter, day_of, load_with_lead, now_ns, warmup_lead_ns};
use crate::{MarketFeed, VenueError};
use anyhow::{Result, anyhow};
use chrono::NaiveDate;
use rust_decimal::Decimal;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use stockwise_bus::holidays::{ExtraDays, is_trading_day};
use stockwise_bus::hours::{Hours, close_final_ns, day_start_ns, session_day};
use stockwise_engine::LimitedBy;
use stockwise_engine::calendar::{BarSize, trading_day, week_start};
use stockwise_types::{Bar, InstrumentId, MarketEvent};
use stockwise_vault::{SegmentKind, Vault, series_key};

const MINUTE_NS: i64 = 60 * 1_000_000_000;
const HOUR_NS: i64 = 60 * MINUTE_NS;

/// How long after its end a bar is still open to a late last minute. Some prices of Yahoo come 15 or 20
/// minutes late, and a share need not trade in every minute.
pub const LATE_MINUTE_NS: i64 = 30 * MINUTE_NS;

/// How far back the free sources have minutes, less a day so that none is asked for in vain.
const MINUTES_KEPT_NS: i64 = 29 * DAY_NS;

/// Fewer bars than this are not worth a test.
const MIN_TESTED: usize = 5;

/// The size of the bars that a strategy sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TimeFrame {
    /// One minute, as saved.
    M1,
    M5,
    M15,
    M30,
    H1,
    /// A day, as saved.
    D1,
    W1,
}

impl From<SegmentKind> for TimeFrame {
    /// The size of saved bars.
    fn from(kind: SegmentKind) -> Self {
        if kind == SegmentKind::Bars1m {
            Self::M1
        } else {
            Self::D1
        }
    }
}

impl fmt::Display for TimeFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(self.name())
    }
}

impl TimeFrame {
    /// Every size, the smallest first.
    pub const ALL: [Self; 7] = [
        Self::M1,
        Self::M5,
        Self::M15,
        Self::M30,
        Self::H1,
        Self::D1,
        Self::W1,
    ];

    /// The size for a name such as `1h`.
    pub fn parse(name: &str) -> Result<Self, String> {
        let name = name.trim().to_ascii_lowercase();
        if name == "d" {
            return Ok(Self::D1);
        }
        let found = Self::ALL.into_iter().find(|frame| frame.name() == name);
        found.ok_or_else(|| {
            let all = Self::ALL.map(Self::name).join(", ");
            format!("unsupported bar size `{name}`: expected one of {all}")
        })
    }

    /// The name on the command line.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::M1 => "1m",
            Self::M5 => "5m",
            Self::M15 => "15m",
            Self::M30 => "30m",
            Self::H1 => "1h",
            Self::D1 => "1d",
            Self::W1 => "1w",
        }
    }

    /// The same size, as the rules of a strategy know it.
    #[must_use]
    pub fn bar_size(self) -> BarSize {
        BarSize::parse(self.name()).unwrap_or(BarSize::DAY)
    }

    /// The name in a sentence, before "bars".
    #[must_use]
    pub const fn adjective(self) -> &'static str {
        match self {
            Self::M1 => "1-minute",
            Self::M5 => "5-minute",
            Self::M15 => "15-minute",
            Self::M30 => "30-minute",
            Self::H1 => "hourly",
            Self::D1 => "daily",
            Self::W1 => "weekly",
        }
    }

    /// The saved bars it comes from.
    #[must_use]
    pub const fn base(self) -> SegmentKind {
        match self {
            Self::D1 | Self::W1 => SegmentKind::Bars1d,
            _ => SegmentKind::Bars1m,
        }
    }

    /// Whether it is shorter than a session.
    #[must_use]
    pub const fn is_intraday(self) -> bool {
        matches!(self.base(), SegmentKind::Bars1m)
    }

    /// Whether it is built from smaller bars.
    #[must_use]
    pub const fn is_built(self) -> bool {
        !matches!(self, Self::M1 | Self::D1)
    }

    /// Length of a full bar.
    #[must_use]
    pub const fn span_ns(self) -> i64 {
        match self {
            Self::M1 => MINUTE_NS,
            Self::M5 => 5 * MINUTE_NS,
            Self::M15 => 15 * MINUTE_NS,
            Self::M30 => 30 * MINUTE_NS,
            Self::H1 => HOUR_NS,
            Self::D1 => DAY_NS,
            Self::W1 => 7 * DAY_NS,
        }
    }

    /// Which volume limits an order that a strategy on such bars sends, as in a backtest on them.
    #[must_use]
    pub const fn limited_by(self) -> LimitedBy {
        match self {
            Self::M1 => LimitedBy::Bar,
            Self::M5 => LimitedBy::Part(5),
            Self::M15 => LimitedBy::Part(15),
            Self::M30 => LimitedBy::Part(30),
            Self::H1 => LimitedBy::Part(60),
            Self::D1 => LimitedBy::Day,
            Self::W1 => LimitedBy::Week,
        }
    }

    /// The size of the bars whose volume limits an order, when minutes add up to them.
    #[must_use]
    pub fn of(limit: LimitedBy) -> Option<Self> {
        let built = Self::ALL.into_iter().filter(|frame| *frame != Self::M1);
        built.into_iter().find(|frame| frame.limited_by() == limit)
    }

    /// Refuse an instrument whose sessions are not known, when the bars begin with the session.
    pub fn ensure(self, id: &InstrumentId) -> Result<(), String> {
        if self.is_built() && self.is_intraday() && Hours::of(id).is_none() {
            return Err(format!(
                "the opening hours of the exchange of {id} are not known here, so its {} bars cannot be built; use `1m`, `1d` or `1w`",
                self.adjective()
            ));
        }
        Ok(())
    }

    /// What two bars of `id` have in common when they are the same bar, later ones having more.
    #[must_use]
    pub fn key(self, id: &InstrumentId, open_ns: i64) -> i64 {
        match self {
            Self::W1 => week_start(id, trading_day(id, open_ns)),
            _ => series_key(self.base(), open_ns),
        }
    }

    /// How far before a test to start loading to get `bars` bars.
    #[must_use]
    pub fn lead_ns(self, bars: usize) -> i64 {
        /// The shortest full session, in Taipei.
        const SHORTEST_SESSION_NS: i64 = 270 * MINUTE_NS;
        if !self.is_built() || bars == 0 {
            return warmup_lead_ns(bars, self.base());
        }
        let days = if self == Self::W1 {
            bars.saturating_mul(7).saturating_add(14)
        } else {
            let each = usize::try_from(SHORTEST_SESSION_NS / self.span_ns()).unwrap_or(1);
            bars.div_ceil(each).saturating_mul(3) / 2 + 5
        };
        let days = i64::try_from(days).unwrap_or(i64::MAX);
        days.saturating_mul(DAY_NS)
    }

    /// Where to start loading the saved bars. A week is loaded from its first day on, so that nothing is
    /// missing when that is a holiday; one that opened before `from` only gets the strategy ready. The minutes of a week, which are the default, make few
    /// hours, so without a `from` it is all that the vault and the free sources have.
    pub fn base_from(
        self,
        vault: &Vault,
        id: &InstrumentId,
        from: Option<i64>,
        to: Option<i64>,
    ) -> Result<Option<i64>> {
        if self == Self::W1 {
            let first = |from| week_start(id, trading_day(id, from)) * DAY_NS - 6 * HOUR_NS;
            return Ok(from.map(first));
        }
        if from.is_some() || !self.is_built() {
            return Ok(from);
        }
        let end = to.unwrap_or_else(now_ns).min(now_ns());
        let (saved, damaged) = vault.read_undamaged(id, self.base())?;
        let saved = saved.first().map(|b| b.open_ts_ns);
        let saved = saved.into_iter().chain(damaged.first().map(|d| d.span.0));
        let first = saved.chain([end - MINUTES_KEPT_NS]).min();
        Ok(first)
    }

    /// The finished bars of this size in `bars`, which are saved ones of `id` in the order of time.
    /// Those are returned as they are when no size has to be built.
    pub fn build(self, bars: Vec<Bar>, known: Known) -> Result<Vec<Bar>, String> {
        self.build_with(bars, known, &ExtraDays::default())
    }

    /// Like [`Self::build`], using user-added `holidays` when deciding whether a week whose last
    /// weekday is closed has already ended.
    pub fn build_with(
        self,
        bars: Vec<Bar>,
        known: Known,
        holidays: &ExtraDays,
    ) -> Result<Vec<Bar>, String> {
        let Some(id) = bars.first().map(|b| b.instrument.clone()) else {
            return Ok(bars);
        };
        if !self.is_built() {
            return Ok(bars);
        }
        self.ensure(&id)?;
        let hours = Hours::of(&id).filter(|_| self.is_intraday());
        // Bars by the start of theirs, with the start and the end that the calendar gives it.
        let mut groups: Vec<(i64, i64, Vec<Bar>)> = Vec::new();
        for bar in bars {
            let part = match hours {
                Some(hours) => hours.part(bar.open_ts_ns, self.span_ns()),
                None => {
                    let start = week_start(&id, trading_day(&id, bar.open_ts_ns)) * DAY_NS;
                    Some((start, start + 7 * DAY_NS))
                }
            };
            let Some((start, end)) = part else {
                continue;
            };
            match groups.last_mut() {
                Some((last, _, group)) if *last == start => group.push(bar),
                _ => groups.push((start, end, vec![bar])),
            }
        }
        let count = groups.len();
        let whole = |(n, (start, end, group)): (usize, (i64, i64, Vec<Bar>))| {
            let begun = n > 0 || self.is_whole_from_start(&id, start, &group[0], known.from);
            let over =
                n + 1 < count || self.is_over(&id, end, &group[group.len() - 1], known, holidays);
            (begun && over).then(|| self.join(start, end, group))?
        };
        Ok(groups.into_iter().enumerate().filter_map(whole).collect())
    }

    /// Whether nothing of the first bar is missing at its start.
    fn is_whole_from_start(
        self,
        id: &InstrumentId,
        start: i64,
        first: &Bar,
        from: Option<i64>,
    ) -> bool {
        if self == Self::W1 {
            // Up to Monday, the third day of a week of shares and the first of coins.
            let monday = start / DAY_NS + if id.is_crypto_pair() { 0 } else { 2 };
            // Some sources stamp Indian bars at midnight there.
            let hours = Hours::of(id).filter(|_| !id.is_indian_market());
            let open = hours.and_then(|h| Some(h.on_day(monday)?.0));
            let open = open.unwrap_or(monday * DAY_NS - 6 * HOUR_NS);
            return trading_day(id, first.open_ts_ns) <= monday
                || from.is_some_and(|from| from <= open);
        }
        first.open_ts_ns == start || from.is_some_and(|from| from <= start)
    }

    /// Whether the last bar has ended and nothing of it can still come.
    fn is_over(
        self,
        id: &InstrumentId,
        end: i64,
        last: &Bar,
        known: Known,
        holidays: &ExtraDays,
    ) -> bool {
        if self == Self::W1 {
            // Without a bar of its last known trading day that may be an unlisted holiday, late, or unasked.
            return trading_day(id, last.open_ts_ns) >= last_week_day(id, end, holidays)
                || (last_moment(id, end) <= known.to && settled_ns(id, end) <= known.now);
        }
        end - 1 <= known.to
            && end <= known.now
            && (last.open_ts_ns >= end - MINUTE_NS || end + LATE_MINUTE_NS <= known.now)
    }

    /// From when on a strategy can decide on the finished `bar`: once its close can be the official one. A week
    /// whose last days had no trading is over later, unless those days are known holidays.
    #[must_use]
    pub fn decidable_ns(self, bar: &Bar) -> i64 {
        self.decidable_ns_with(bar, &ExtraDays::default())
    }

    /// Like [`Self::decidable_ns`], using user-added `holidays` for weekly bars.
    #[must_use]
    pub fn decidable_ns_with(self, bar: &Bar, holidays: &ExtraDays) -> i64 {
        let (id, close_ns) = (&bar.instrument, bar.close_ts_ns);
        match self {
            Self::D1 => close_final_ns(id, bar.open_ts_ns, close_ns),
            Self::W1 => {
                let end = (self.key(id, bar.open_ts_ns) + 7) * DAY_NS;
                if session_day(id, close_ns) >= last_week_day(id, end, holidays) {
                    // By the open of its last day, which a week does not say.
                    close_final_ns(id, close_ns - HOUR_NS, close_ns)
                } else {
                    settled_ns(id, end)
                }
            }
            _ => close_ns,
        }
    }

    /// The last moment of the days that `bar` stands for. For a week that is its last day also when there was
    /// no trading on it: who asks for prices up to here gets the same weeks of another symbol.
    #[must_use]
    pub fn last_moment(self, bar: &Bar) -> i64 {
        if self != Self::W1 {
            return bar.close_ts_ns;
        }
        let end = (self.key(&bar.instrument, bar.open_ts_ns) + 7) * DAY_NS;
        last_moment(&bar.instrument, end).max(bar.close_ts_ns)
    }

    /// The last day of the week that begins with `open_ns`, as `--to` names it, also when there was no trading on
    /// it. None for other sizes.
    #[must_use]
    pub fn last_day(self, id: &InstrumentId, open_ns: i64) -> Option<String> {
        let day = (self == Self::W1).then(|| self.key(id, open_ns) + 6)?;
        let day = NaiveDate::from_epoch_days(i32::try_from(day).ok()?)?;
        Some(day.to_string())
    }

    /// Whether a bar of minutes begins after the open of its session. A test without a first day can begin with
    /// one, because the bars before got the averages ready. No date says that: `--from` begins with the session.
    #[must_use]
    pub fn is_within_a_session(self, id: &InstrumentId, open_ns: i64) -> bool {
        let session = Hours::of(id).filter(|_| self.base() == SegmentKind::Bars1m);
        let session = session.and_then(|hours| hours.on_day(hours.day(open_ns)));
        session.is_some_and(|(open, _)| open < open_ns)
    }

    /// The latest [`Self::last_moment`] of the bars in `events`.
    #[must_use]
    pub fn last_of(self, events: &[MarketEvent]) -> Option<i64> {
        let last = events.iter().map(|event| match event {
            MarketEvent::Bar(bar) => self.last_moment(bar),
            _ => event.ts_ns(),
        });
        last.max()
    }

    /// One bar out of `group`, which is not empty.
    fn join(self, start: i64, end: i64, group: Vec<Bar>) -> Option<Bar> {
        let (first, last) = (group.first()?, group.last()?);
        let (open_ts_ns, close_ts_ns) = if self == Self::W1 {
            (first.open_ts_ns, last.close_ts_ns)
        } else {
            (start, end - 1)
        };
        Some(Bar {
            instrument: last.instrument.clone(),
            open_ts_ns,
            close_ts_ns,
            open: first.open,
            high: group.iter().map(|b| b.high).max()?,
            low: group.iter().map(|b| b.low).min()?,
            close: last.close,
            volume: group
                .iter()
                .try_fold(Decimal::ZERO, |sum, b| sum.checked_add(b.volume))?,
        })
    }

    /// Start and end of the newest bar of `id` that should have ended by `now_ns`. Holidays are not known.
    #[must_use]
    pub fn newest(self, id: &InstrumentId, now_ns: i64) -> Option<(i64, i64)> {
        let hours = Hours::of(id)?;
        let today = hours.day(now_ns);
        let mut sessions = (0..14).filter_map(|back| hours.on_day(today - back));
        let (open, end) = sessions.find(|(open, _)| *open < now_ns)?;
        let (part, part_end) = hours.part(now_ns.min(end - 1), self.span_ns())?;
        if part_end <= now_ns {
            return Some((part, part_end));
        }
        if part > open {
            return hours.part(part - 1, self.span_ns());
        }
        let (_, end) = sessions.next()?;
        hours.part(end - 1, self.span_ns())
    }

    /// Refuse to go on from the finished `bars` of `id` when they are fewer than the `warmup` that the
    /// strategy needs before it can decide.
    pub fn check_ready(self, id: &InstrumentId, bars: &[Bar], warmup: usize) -> Result<(), String> {
        if !self.is_built() || bars.len() >= warmup {
            return Ok(());
        }
        let since = bars.first().map_or_else(String::new, |first| {
            format!(", from {} on", day_of(first.open_ts_ns))
        });
        Err(format!(
            "the strategy needs {warmup} {} bars of {id} before its first signal, and its {} prices give {}{since}. {}",
            self.adjective(),
            Self::from(self.base()).adjective(),
            bars.len(),
            self.advice()
        ))
    }

    const fn advice(self) -> &'static str {
        if self.is_intraday() {
            "The free sources keep 1-minute prices for about a month. Use fewer bars in the strategy, `--resolution 1d`, or for a backtest minutes of your own (`vault import --resolution 1m`)"
        } else {
            "Use fewer bars in the strategy, or `--resolution 1d`"
        }
    }

    /// Refuse a test that would have less than was asked for, because the source of `id` does not go
    /// back far enough. `bars` are the built ones, those before `from` included, and `warmup` is how
    /// many the strategy needs before it can decide.
    pub fn check_history(
        self,
        id: &InstrumentId,
        bars: &[Bar],
        from: Option<i64>,
        warmup: usize,
    ) -> Result<(), String> {
        if !self.is_built() {
            return Ok(());
        }
        let (size, source) = (self.adjective(), TimeFrame::from(self.base()).adjective());
        let advice = self.advice();
        let Some(first) = bars.first().map(|b| b.open_ts_ns) else {
            return Err(format!(
                "there are too few {source} prices of {id} for one whole {} bar in these dates. {advice}",
                self.name()
            ));
        };
        // Weekends and holidays are no gap.
        let slack = if self.is_intraday() { 5 } else { 14 } * DAY_NS;
        if let Some(from) = from.filter(|from| first - from > slack) {
            return Err(format!(
                "the {source} prices of {id} give {size} bars from {} on, and the test was to begin on {}. Begin it later. {advice}",
                day_of(first),
                day_of(from)
            ));
        }
        if from.is_none() && bars.len() < warmup {
            return self.check_ready(id, bars, warmup);
        }
        let ready = from.map_or(bars.len().saturating_sub(MIN_TESTED), |from| {
            bars.partition_point(|b| b.open_ts_ns < from)
        });
        if ready < warmup {
            let when = from.map_or_else(
                || format!("and {MIN_TESTED} to test, and there are {}", bars.len()),
                |from| format!("and there are {ready} before {}", day_of(from)),
            );
            return Err(format!(
                "the strategy needs {warmup} {size} bars of {id} before its first signal {when}: its {source} prices begin on {}. {advice}",
                day_of(first)
            ));
        }
        Ok(())
    }
}

/// Last expected trading day of a week ending before `end` (UTC midnight), skipping known holidays.
fn last_week_day(id: &InstrumentId, end: i64, holidays: &ExtraDays) -> i64 {
    let nominal = end / DAY_NS - 1;
    if id.is_crypto_pair() {
        return nominal;
    }
    let first = end / DAY_NS - 7;
    (first..=nominal)
        .rev()
        .find(|&day| {
            NaiveDate::from_epoch_days(i32::try_from(day).unwrap_or_default())
                .is_some_and(|date| is_trading_day(id, date, holidays))
        })
        .unwrap_or(nominal)
}

/// When a week that ends before `end`, a midnight in UTC, is over without a bar of its last day. By noon on
/// Saturday in UTC, all of Friday's sessions have been over for many hours.
fn settled_ns(id: &InstrumentId, end: i64) -> i64 {
    if id.is_crypto_pair() {
        end + HOUR_NS
    } else {
        end + DAY_NS / 2
    }
}

/// The last moment, at the exchange of `id`, of the last day of a week that ends before `end`.
fn last_moment(id: &InstrumentId, end: i64) -> i64 {
    day_start_ns(id, end / DAY_NS - 1) + DAY_NS - 1
}

/// What the saved bars given to [`TimeFrame::build`] stand for.
#[derive(Debug, Clone, Copy)]
pub struct Known {
    /// None is missing from here on. Without it, a first bar counts only when it begins with its start.
    pub from: Option<i64>,
    /// Later ones were not asked for.
    pub to: i64,
    /// The time now.
    pub now: i64,
}

impl Known {
    /// Bars that were loaded for a test of `(from, to)`.
    #[must_use]
    pub fn of(frame: TimeFrame, from: Option<i64>, to: Option<i64>) -> Self {
        Self {
            // The sources drop their oldest minutes at any moment of a day.
            from: from.filter(|_| !frame.is_intraday()),
            to: to.unwrap_or(i64::MAX),
            now: now_ns(),
        }
    }

    /// The same when nobody could be asked for newer bars than `bars`, for example without a connection.
    /// Then a last bar that lacks its end is not over: what is missing may only not be here.
    #[must_use]
    pub fn at_the_end_of(self, bars: &[Bar]) -> Self {
        let end = bars.last().map_or(self.now, |b| b.close_ts_ns + 1);
        Self {
            now: self.now.min(end),
            ..self
        }
    }
}

/// Notes whether the saved bars had to do because the refresh failed.
struct Watching<'a> {
    report: &'a dyn Reporter,
    stale: AtomicBool,
}

impl Reporter for Watching<'_> {
    fn note(&self, note: Note<'_>) {
        if matches!(note, Note::Stale { .. }) {
            self.stale.store(true, Ordering::Relaxed);
        }
        self.report.note(note);
    }

    fn hint(&self, id: &InstrumentId, error: &VenueError) -> String {
        self.report.hint(id, error)
    }

    fn warn(&self, text: &str) {
        self.report.warn(text);
    }
}

/// [`load_with_lead`] for bars of any size.
pub async fn load(
    feed: &dyn MarketFeed,
    vault: &Vault,
    id: &InstrumentId,
    frame: TimeFrame,
    (from, to): (Option<i64>, Option<i64>),
    lead_ns: i64,
    report: &dyn Reporter,
) -> Result<Vec<Bar>> {
    frame.ensure(id).map_err(|e| anyhow!(e))?;
    let range = (frame.base_from(vault, id, from, to)?, to);
    // Without a first day the strategy gets ready on the first bars there are.
    let lead_ns = if from.is_some() { lead_ns } else { 0 };
    let report = Watching {
        report,
        stale: AtomicBool::new(false),
    };
    let bars = load_with_lead(feed, vault, id, frame.base(), range, lead_ns, &report).await?;
    let start = range.0.map(|from| from.saturating_sub(lead_ns));
    let mut known = Known::of(frame, start, to);
    if report.stale.into_inner() {
        known = known.at_the_end_of(&bars);
    }
    frame.build(bars, known).map_err(|e| anyhow!(e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use stockwise_types::Price;

    fn at(time: &str) -> i64 {
        let time = chrono::DateTime::parse_from_rfc3339(time).unwrap();
        time.timestamp_nanos_opt().unwrap()
    }

    fn clock(ns: i64) -> String {
        let time = chrono::DateTime::from_timestamp_nanos(ns);
        time.format("%m-%d %H:%M").to_string()
    }

    /// A bar from `open` on whose prices all follow from `n`.
    fn bar(symbol: &str, open_ts_ns: i64, len_ns: i64, n: i64) -> Bar {
        let price = |v: i64| Price::try_new(Decimal::from(v)).unwrap();
        Bar {
            instrument: symbol.parse().unwrap(),
            open_ts_ns,
            close_ts_ns: open_ts_ns + len_ns - 1,
            open: price(1000 + n),
            high: price(1003 + n),
            low: price(998 + n),
            close: price(1001 + n),
            volume: dec!(10),
        }
    }

    /// The minutes from one time to just before another.
    fn minutes(symbol: &str, from: &str, to: &str) -> Vec<Bar> {
        let (from, to) = (at(from), at(to));
        let opens = (0..).map(|n| (n, from + n * MINUTE_NS));
        opens
            .take_while(|(_, open)| *open < to)
            .map(|(n, open)| bar(symbol, open, MINUTE_NS, n))
            .collect()
    }

    /// Daily bars that open at each of `opens` and last six hours.
    fn days(symbol: &str, opens: &[&str]) -> Vec<Bar> {
        let opens = opens.iter().enumerate();
        opens
            .map(|(n, open)| bar(symbol, at(open), 6 * HOUR_NS, n as i64))
            .collect()
    }

    fn known(now: &str) -> Known {
        Known {
            from: None,
            to: i64::MAX,
            now: at(now),
        }
    }

    /// A rule on daily bars sees the weeks that a test on weekly bars has, holidays and all.
    #[test]
    fn weeks_in_a_daily_rule_are_those_of_a_weekly_test() {
        use stockwise_engine::{
            CostModel, DividendSet, FillModel, FillTiming, ReplayConfig, run_replay,
        };
        use stockwise_types::{Currency, Money, RiskLimits};
        for symbol in ["AAPL", "RELIANCE.NS", "BTC-USD", "BHP.AX"] {
            let hour = if symbol == "BHP.AX" { 23 } else { 5 };
            let first = at("2026-01-04T00:00:00Z") + hour * HOUR_NS;
            // Every fourth or seventh day is a holiday, so weeks begin and end on each weekday.
            let traded = |n: &i64| {
                let open = first + n * DAY_NS;
                let id: InstrumentId = symbol.parse().unwrap();
                let weekday = (trading_day(&id, open) + 3).rem_euclid(7);
                n % 4 != 1 && n % 7 != 3 && (weekday < 5 || id.is_crypto_pair())
            };
            let days: Vec<Bar> = (0..150)
                .filter(traded)
                .map(|n| bar(symbol, first + n * DAY_NS, 6 * HOUR_NS, (n * 37) % 101))
                .collect();
            let weeks = TimeFrame::W1
                .build(days.clone(), known("2027-01-01T00:00:00Z"))
                .unwrap();
            assert!(weeks.len() > 18, "{symbol}: {}", weeks.len());
            // The weekly bars as another symbol: each ends with its last day, and counts there from then on.
            for (value, part) in [
                ("open", (|b: &Bar| b.open) as fn(&Bar) -> Price),
                ("high", |b| b.high),
                ("low", |b| b.low),
                ("close", |b| b.close),
            ] {
                // A share that always closes at the value of the newest week before that of the day.
                let id: InstrumentId = symbol.parse().unwrap();
                let week = |b: &Bar| week_start(&id, trading_day(&id, b.open_ts_ns));
                let answers = days.iter().filter_map(|day| {
                    let known = weeks.iter().rev().find(|w| week(w) < week(day))?;
                    let price = part(known);
                    Some(Bar {
                        instrument: "ANSWER".parse().unwrap(),
                        open: price,
                        high: price,
                        low: price,
                        close: price,
                        ..day.clone()
                    })
                });
                let answers: Vec<_> = answers.collect();
                let text = format!(
                    "name = 'r'\nkind = 'rules'\norder_qty = '1'\nentry = ['{value} on 1w > 0']\n\
                     exit = [{{ any_of = ['{value} on 1w > close of ANSWER', '{value} on 1w < close of ANSWER'] }}]"
                );
                let spec = stockwise_engine::TomlStrategySpec::from_toml(&text).unwrap();
                let mut strategy = spec.with_references(answers.clone()).build().unwrap();
                let cfg = ReplayConfig {
                    initial_cash: Money::new(dec!(100_000), Currency::USD),
                    cost_model: CostModel::none(),
                    risk_limits: RiskLimits {
                        max_order_notional: dec!(100_000),
                        max_position_weight_pct: dec!(100),
                        max_daily_loss: dec!(100_000),
                        kill_switch_armed: false,
                    },
                    allow_short: false,
                    fill_timing: FillTiming::SameClose,
                    fill_model: FillModel::Fixed,
                    dividends: DividendSet::default(),
                };
                let events: Vec<_> = days.iter().cloned().map(MarketEvent::Bar).collect();
                let result = run_replay(strategy.as_mut(), &events, &cfg).unwrap();
                // Bought once and never sold. The rule leaves the first week out, which can be a part.
                assert_eq!(
                    result.fills.len(),
                    1,
                    "{symbol} {value}: {:?}",
                    result.fills
                );
            }
        }
    }

    fn times(frame: TimeFrame, bars: Vec<Bar>, known: Known) -> Vec<(String, String)> {
        let built = frame.build(bars, known).unwrap();
        let time = |b: &Bar| (clock(b.open_ts_ns), clock(b.close_ts_ns + 1));
        built.iter().map(time).collect()
    }

    fn pair(a: &str, b: &str) -> (String, String) {
        (a.into(), b.into())
    }

    const LATER: &str = "2027-06-01T00:00:00Z";

    #[test]
    fn names_are_read_and_others_refused() {
        for frame in TimeFrame::ALL {
            assert_eq!(TimeFrame::parse(frame.name()), Ok(frame));
        }
        assert_eq!(TimeFrame::parse(" 1H "), Ok(TimeFrame::H1));
        assert_eq!(TimeFrame::parse("d"), Ok(TimeFrame::D1));
        let why = TimeFrame::parse("4h").unwrap_err();
        assert!(why.contains("1m, 5m, 15m, 30m, 1h, 1d, 1w"), "{why}");
    }

    #[test]
    fn saved_sizes_stay_as_they_are() {
        // The closing price as a minute of its own, and a day of a weekend.
        let bars = minutes("AAPL", "2026-12-22T20:58:00Z", "2026-12-22T21:01:00Z");
        for frame in [TimeFrame::M1, TimeFrame::D1] {
            let known = known("2026-12-22T21:00:00Z");
            assert_eq!(frame.build(bars.clone(), known).unwrap(), bars);
        }
    }

    #[test]
    fn an_hour_has_the_prices_of_its_minutes() {
        let bars = minutes("AAPL", "2026-12-22T14:30:00Z", "2026-12-22T21:01:00Z");
        let built = TimeFrame::H1.build(bars.clone(), known(LATER)).unwrap();
        assert_eq!(built.len(), 7);
        let first = &built[0];
        assert_eq!(first.open, bars[0].open);
        assert_eq!(first.close, bars[59].close);
        assert_eq!(first.low, bars[0].low);
        assert_eq!(first.high, bars[59].high);
        assert_eq!(first.volume, dec!(600));
        // The last one is half an hour, and the closing price after the session is not in it.
        let last = &built[6];
        assert_eq!(clock(last.open_ts_ns), "12-22 20:30");
        assert_eq!(clock(last.close_ts_ns + 1), "12-22 21:00");
        assert_eq!((last.close, last.volume), (bars[389].close, dec!(300)));
        // Every size holds all that was traded.
        for (frame, count) in [
            (TimeFrame::M5, 78),
            (TimeFrame::M15, 26),
            (TimeFrame::M30, 13),
        ] {
            let built = frame.build(bars.clone(), known(LATER)).unwrap();
            assert_eq!(built.len(), count, "{frame}");
            let volume: Decimal = built.iter().map(|b| b.volume).sum();
            assert_eq!(volume, dec!(3900), "{frame}");
        }
    }

    #[test]
    fn hours_begin_with_the_session_of_each_exchange() {
        for (symbol, from, to, first, last) in [
            (
                "RELIANCE.NS",
                "2026-12-22T03:45:00Z",
                "2026-12-22T10:00:00Z",
                ("12-22 03:45", "12-22 04:45"),
                ("12-22 09:45", "12-22 10:00"),
            ),
            (
                "VOD.L",
                "2026-12-22T08:00:00Z",
                "2026-12-22T16:30:00Z",
                ("12-22 08:00", "12-22 09:00"),
                ("12-22 16:00", "12-22 16:30"),
            ),
            // Summer time in London, and in Sydney, whose day begins on the evening before in UTC.
            (
                "VOD.L",
                "2026-07-22T07:00:00Z",
                "2026-07-22T15:30:00Z",
                ("07-22 07:00", "07-22 08:00"),
                ("07-22 15:00", "07-22 15:30"),
            ),
            (
                "BHP.AX",
                "2026-12-21T23:00:00Z",
                "2026-12-22T05:00:00Z",
                ("12-21 23:00", "12-22 00:00"),
                ("12-22 04:00", "12-22 05:00"),
            ),
            (
                "BHP.AX",
                "2026-07-22T00:00:00Z",
                "2026-07-22T06:00:00Z",
                ("07-22 00:00", "07-22 01:00"),
                ("07-22 05:00", "07-22 06:00"),
            ),
            (
                "BTC-USD",
                "2026-12-19T00:00:00Z",
                "2026-12-21T00:00:00Z",
                ("12-19 00:00", "12-19 01:00"),
                ("12-20 23:00", "12-21 00:00"),
            ),
        ] {
            let built = times(TimeFrame::H1, minutes(symbol, from, to), known(LATER));
            assert_eq!(built.first(), Some(&pair(first.0, first.1)), "{symbol}");
            assert_eq!(built.last(), Some(&pair(last.0, last.1)), "{symbol}");
        }
    }

    #[test]
    fn a_half_day_and_a_holiday_have_only_the_hours_that_traded() {
        // New York closed at 13:00 on 27 November 2026, after a holiday.
        let bars = [
            minutes("AAPL", "2026-11-25T14:30:00Z", "2026-11-25T21:00:00Z"),
            minutes("AAPL", "2026-11-27T14:30:00Z", "2026-11-27T18:00:00Z"),
            minutes("AAPL", "2026-11-30T14:30:00Z", "2026-11-30T15:30:00Z"),
        ]
        .concat();
        let built = times(TimeFrame::H1, bars, known(LATER));
        assert_eq!(built.len(), 7 + 4 + 1);
        assert_eq!(built[7], pair("11-27 14:30", "11-27 15:30"));
        assert_eq!(built[10], pair("11-27 17:30", "11-27 18:30"));
        assert_eq!(built[11], pair("11-30 14:30", "11-30 15:30"));
    }

    #[test]
    fn a_bar_that_is_not_over_or_not_whole_is_left_out() {
        let all = minutes("AAPL", "2026-12-22T14:30:00Z", "2026-12-22T16:30:00Z");
        let count = |bars: &[Bar], known| times(TimeFrame::H1, bars.to_vec(), known).len();
        // Within the second hour, and with its last minute there.
        assert_eq!(count(&all[..90], known("2026-12-22T16:00:00Z")), 1);
        assert_eq!(count(&all, known("2026-12-22T16:29:59Z")), 1);
        assert_eq!(count(&all, known("2026-12-22T16:30:00Z")), 2);
        // The last minute is late, or nothing traded in it: a later one settles it, or half an hour.
        let late = &all[..119];
        assert_eq!(count(late, known("2026-12-22T16:31:00Z")), 1);
        assert_eq!(count(late, known("2026-12-22T17:00:00Z")), 2);
        let next = bar("AAPL", at("2026-12-22T16:33:00Z"), MINUTE_NS, 0);
        assert_eq!(
            count(&[late, &[next]].concat(), known("2026-12-22T16:34:00Z")),
            2
        );
        // Without a connection a later minute may only be missing here.
        assert_eq!(count(late, known(LATER).at_the_end_of(late)), 1);
        assert_eq!(count(&all, known(LATER).at_the_end_of(&all)), 2);
        // The dates that were asked for end before.
        let cut = Known {
            to: at("2026-12-22T16:00:00Z"),
            ..known(LATER)
        };
        assert_eq!(count(&all[..91], cut), 1);
        // The first one began before the first minute that is there, unless nothing traded until then.
        assert_eq!(count(&all[7..], known(LATER)), 1);
        let since = |time: &str| Known {
            from: Some(at(time)),
            ..known(LATER)
        };
        assert_eq!(count(&all[7..], since("2026-12-22T14:30:00Z")), 2);
        assert_eq!(count(&all[7..], since("2026-12-22T14:31:00Z")), 1);
    }

    #[test]
    fn a_week_ends_with_its_last_trading_day() {
        // Good Friday was on 3 April 2026, and Monday the 6th a holiday in London.
        let bars = days(
            "VOD.L",
            &[
                "2026-03-30T07:00:00Z",
                "2026-03-31T07:00:00Z",
                "2026-04-01T07:00:00Z",
                "2026-04-02T07:00:00Z",
                "2026-04-07T07:00:00Z",
                "2026-04-08T07:00:00Z",
                "2026-04-09T07:00:00Z",
                "2026-04-10T07:00:00Z",
                "2026-04-13T07:00:00Z",
            ],
        );
        let built = TimeFrame::W1.build(bars.clone(), known(LATER)).unwrap();
        let time = |b: &Bar| (clock(b.open_ts_ns), clock(b.close_ts_ns + 1));
        assert_eq!(time(&built[0]), pair("03-30 07:00", "04-02 13:00"));
        assert_eq!(time(&built[1]), pair("04-07 07:00", "04-10 13:00"));
        assert_eq!(
            (built[0].open, built[0].close),
            (bars[0].open, bars[3].close)
        );
        assert_eq!(
            (built[1].open, built[1].close),
            (bars[4].open, bars[7].close)
        );
        assert_eq!(built[1].volume, dec!(40));

        // Without Friday's bar nobody knows on Thursday that the week is over.
        let count = |bars: &[Bar], known| times(TimeFrame::W1, bars.to_vec(), known).len();
        assert_eq!(count(&bars[..4], known("2026-04-02T20:00:00Z")), 0);
        assert_eq!(count(&bars[..4], known("2026-04-03T20:00:00Z")), 0);
        assert_eq!(count(&bars[..4], known("2026-04-04T12:00:00Z")), 1);
        // With it the week is over at once, and Monday to Thursday are no week.
        assert_eq!(count(&bars[..8], known("2026-04-10T16:00:00Z")), 2);
        assert_eq!(count(&bars[..7], known("2026-04-09T16:00:00Z")), 1);
        // Without a connection the days after the last one may only be missing here.
        let offline = known(LATER).at_the_end_of(&bars[..7]);
        assert_eq!(count(&bars[..7], offline), 1);
        let offline = known(LATER).at_the_end_of(&bars[..8]);
        assert_eq!(count(&bars[..8], offline), 2);
        // A test that ends on Wednesday has no bar of that week, also years later.
        let cut = Known {
            to: at("2026-04-08T23:59:59Z"),
            ..known(LATER)
        };
        assert_eq!(count(&bars[..6], cut), 1);
        // One that ends on Good Friday has the week before it, once that is known to be over.
        let friday = |now| Known {
            to: at("2026-04-04T00:00:00Z") - 1,
            ..known(now)
        };
        assert_eq!(count(&bars[..4], friday(LATER)), 1);
        assert_eq!(count(&bars[..4], friday("2026-04-04T11:59:00Z")), 0);
        // One that ends on Thursday has not: nobody asked for Friday.
        let thursday = Known {
            to: at("2026-04-03T00:00:00Z") - 1,
            ..known(LATER)
        };
        assert_eq!(count(&bars[..4], thursday), 0);
        // One that begins on Wednesday has the next week only. Whether a first Tuesday follows a holiday is
        // not known without the day the prices were asked from.
        assert_eq!(count(&bars[2..8], known(LATER)), 1);
        assert_eq!(count(&bars[4..8], known(LATER)), 0);
        let whole = Known {
            from: Some(at("2026-04-06T00:00:00Z")),
            ..known(LATER)
        };
        assert_eq!(count(&bars[4..8], whole), 1);
    }

    #[test]
    fn weeks_of_other_places_and_of_coins() {
        // Five days from the first open on, each a day after the other.
        let week = |symbol: &str, first: &str, count: i64| -> Vec<Bar> {
            let first = at(first);
            (0..count)
                .map(|n| bar(symbol, first + n * DAY_NS, 6 * HOUR_NS, n))
                .collect()
        };
        for (symbol, first, open, close) in [
            ("AAPL", "2026-12-14T14:30:00Z", "12-14 14:30", "12-18 20:30"),
            (
                "RELIANCE.NS",
                "2026-12-14T03:45:00Z",
                "12-14 03:45",
                "12-18 09:45",
            ),
            (
                "BHP.AX",
                "2026-12-13T23:00:00Z",
                "12-13 23:00",
                "12-18 05:00",
            ),
        ] {
            let built = times(
                TimeFrame::W1,
                week(symbol, first, 5),
                known("2026-12-18T21:00:00Z"),
            );
            assert_eq!(built, [pair(open, close)], "{symbol}");
        }
        let coins = week("BTC-USD", "2026-12-14T00:00:00Z", 7);
        let now = known("2026-12-21T00:00:00Z");
        let built = times(TimeFrame::W1, coins.clone(), now);
        assert_eq!(built, [pair("12-14 00:00", "12-20 06:00")]);
        assert!(times(TimeFrame::W1, coins[..6].to_vec(), now).is_empty());
        // NSE opened on a Sunday for Diwali. Friday's bar was decided on before.
        let bars = days(
            "INFY.NS",
            &[
                "2026-11-02T03:45:00Z",
                "2026-11-06T03:45:00Z",
                "2026-11-08T12:45:00Z",
                "2026-11-09T03:45:00Z",
                "2026-11-13T03:45:00Z",
            ],
        );
        let built = times(TimeFrame::W1, bars, known(LATER));
        assert_eq!(built[0], pair("11-02 03:45", "11-06 09:45"));
        assert_eq!(built[1], pair("11-08 12:45", "11-13 09:45"));
    }

    /// Whoever asks for the days that a week stands for gets the same week of another symbol, and it can be
    /// decided on when the builder first gives it.
    #[test]
    fn a_week_before_a_holiday_says_until_when_it_goes_and_when_it_is_known() {
        for (symbol, opens, decidable) in [
            // Good Friday was on 3 April 2026.
            (
                "VOD.L",
                ["2026-04-01T07:00:00Z", "2026-04-02T07:00:00Z"],
                "2026-04-04T12:00:00Z",
            ),
            (
                "AAPL",
                ["2026-04-01T13:30:00Z", "2026-04-02T13:30:00Z"],
                "2026-04-04T12:00:00Z",
            ),
            (
                "BHP.AX",
                ["2026-03-31T23:00:00Z", "2026-04-01T23:00:00Z"],
                "2026-04-04T12:00:00Z",
            ),
            // No price of Sunday.
            (
                "BTC-USD",
                ["2026-04-03T00:00:00Z", "2026-04-04T00:00:00Z"],
                "2026-04-06T01:00:00Z",
            ),
        ] {
            let mut bars = days(symbol, &["2026-03-23T14:00:00Z"]);
            bars.extend(days(symbol, &opens));
            let built = TimeFrame::W1.build(bars.clone(), known(LATER)).unwrap();
            let last = built.last().unwrap();
            assert_eq!(last.close_ts_ns, bars[2].close_ts_ns, "{symbol}");
            assert_eq!(TimeFrame::W1.decidable_ns(last), at(decidable), "{symbol}");
            let to = TimeFrame::W1.last_moment(last);
            let weeks = |to, now| {
                let known = Known {
                    from: None,
                    to,
                    now,
                };
                TimeFrame::W1.build(bars.clone(), known).unwrap().len()
            };
            assert_eq!(weeks(to, at(decidable)), built.len(), "{symbol}");
            assert_eq!(weeks(to, at(decidable) - 1), built.len() - 1, "{symbol}");
            assert_eq!(
                weeks(last.close_ts_ns, at(LATER)),
                built.len() - 1,
                "{symbol}"
            );
        }
        // Other sizes end with their close.
        let day = &days("AAPL", &["2026-04-02T13:30:00Z"])[0];
        assert_eq!(TimeFrame::D1.last_moment(day), day.close_ts_ns);
        assert_eq!(TimeFrame::H1.decidable_ns(day), day.close_ts_ns);
    }

    #[test]
    fn a_week_in_sydney_is_whole_from_the_first_day_that_was_asked_for() {
        // Monday, 26 January 2026 was a holiday. That day begins on Sunday at 13:00 UTC.
        let opens = ["01-26", "01-27", "01-28", "01-29"].map(|d| format!("2026-{d}T23:00:00Z"));
        let bars = days("BHP.AX", &opens.each_ref().map(String::as_str));
        let weeks = |from: &str| {
            let known = Known {
                from: Some(at(from)),
                ..known(LATER)
            };
            times(TimeFrame::W1, bars.clone(), known)
        };
        let week = [pair("01-26 23:00", "01-30 05:00")];
        assert_eq!(weeks("2026-01-25T13:00:00Z"), week);
        // From a time within Monday's session on, nobody knows whether something is missing.
        assert!(weeks("2026-01-26T01:00:00Z").is_empty());
    }

    /// What [`crate::history::load_bars`] gives of saved days, an early one of an older version among them.
    #[test]
    fn a_week_in_india_is_there_once_the_close_of_friday_is_final() {
        let opens = [14, 15, 16, 17, 18].map(|d| format!("2026-12-{d}T03:45:00Z"));
        let mut bars = days("INFY.NS", &opens.each_ref().map(String::as_str));
        for bar in &mut bars {
            bar.close_ts_ns = bar.open_ts_ns + 375 * MINUTE_NS - 1;
        }
        let friday = &bars[4];
        let (open, end) = (friday.open_ts_ns, friday.close_ts_ns);
        let last_ns = stockwise_bus::hours::close_final_ns(&friday.instrument, open, end);
        assert!(last_ns > end);
        let weeks = |now: i64| {
            let mut used = bars.clone();
            used.retain(|b| crate::history::has_ended(SegmentKind::Bars1d, b, now));
            let known = Known {
                now,
                ..known(LATER)
            };
            times(TimeFrame::W1, used, known)
        };
        assert!(weeks(end + 1).is_empty());
        assert!(weeks(last_ns - 1).is_empty());
        assert_eq!(weeks(last_ns), [pair("12-14 03:45", "12-18 10:00")]);
    }

    #[test]
    fn an_exchange_without_known_hours_has_weeks_and_no_hours() {
        let id: InstrumentId = "FNZ.NZ".parse().unwrap();
        let why = TimeFrame::H1.ensure(&id).unwrap_err();
        assert!(why.contains("use `1m`, `1d` or `1w`"), "{why}");
        for frame in [TimeFrame::M1, TimeFrame::D1, TimeFrame::W1] {
            assert_eq!(frame.ensure(&id), Ok(()));
        }
    }

    #[test]
    fn the_newest_bar_is_the_last_one_that_ended() {
        let newest = |symbol: &str, now: &str| {
            let id: InstrumentId = symbol.parse().unwrap();
            let (open, end) = TimeFrame::H1.newest(&id, at(now)).unwrap();
            pair(&clock(open), &clock(end))
        };
        assert_eq!(
            newest("AAPL", "2026-12-22T15:29:59Z"),
            pair("12-21 20:30", "12-21 21:00")
        );
        assert_eq!(
            newest("AAPL", "2026-12-22T15:30:00Z"),
            pair("12-22 14:30", "12-22 15:30")
        );
        assert_eq!(
            newest("AAPL", "2026-12-22T21:00:00Z"),
            pair("12-22 20:30", "12-22 21:00")
        );
        assert_eq!(
            newest("AAPL", "2026-12-20T12:00:00Z"),
            pair("12-18 20:30", "12-18 21:00")
        );
        assert_eq!(
            newest("BTC-USD", "2026-12-20T00:00:00Z"),
            pair("12-19 23:00", "12-20 00:00")
        );
    }

    #[test]
    fn too_little_history_is_refused_in_plain_words() {
        let bars = minutes("AAPL", "2026-12-21T14:30:00Z", "2026-12-21T21:00:00Z");
        let hours = TimeFrame::H1.build(bars, known(LATER)).unwrap();
        let id = &hours[0].instrument;
        let check = |from: Option<&str>, warmup| {
            TimeFrame::H1.check_history(id, &hours, from.map(at), warmup)
        };
        assert_eq!(check(None, 2), Ok(()));
        let why = check(None, 3).unwrap_err();
        assert!(
            why.contains("needs 3 hourly bars of AUTO:AAPL")
                || why.contains("needs 3 hourly bars of AAPL"),
            "{why}"
        );
        assert!(why.contains("begin on 2026-12-21"), "{why}");
        assert!(why.contains("about a month"), "{why}");
        let why = check(None, 30).unwrap_err();
        assert!(why.contains("prices give 7, from 2026-12-21 on"), "{why}");
        // Two hours were before that time.
        assert_eq!(check(Some("2026-12-21T16:30:00Z"), 2), Ok(()));
        let why = check(Some("2026-12-21T16:30:00Z"), 3).unwrap_err();
        assert!(why.contains("there are 2 before 2026-12-21"), "{why}");
        let why = check(Some("2026-11-01T00:00:00Z"), 0).unwrap_err();
        assert!(
            why.contains("from 2026-12-21 on, and the test was to begin on 2026-11-01"),
            "{why}"
        );
        // Saved sizes are tested as before.
        assert_eq!(TimeFrame::D1.check_history(id, &hours, Some(0), 99), Ok(()));
        assert!(TimeFrame::W1.check_history(id, &[], None, 0).is_err());
    }

    #[test]
    fn a_week_whose_friday_is_a_known_holiday_ends_on_thursday() {
        use stockwise_bus::holidays::{ExtraDay, HolidayScope};
        // Good Friday 2027-03-26 is a verified NYSE holiday: the week ends after Thursday close.
        let ibm_opens = [
            "2027-03-22T13:30:00Z",
            "2027-03-23T13:30:00Z",
            "2027-03-24T13:30:00Z",
            "2027-03-25T13:30:00Z",
        ];
        let ibm_bars = days("NYSE:IBM", &ibm_opens);
        let thu_close = ibm_bars[3].close_ts_ns;
        let built = TimeFrame::W1
            .build(
                ibm_bars.clone(),
                Known {
                    from: Some(at("2027-03-22T00:00:00Z")),
                    to: i64::MAX,
                    now: thu_close + 60 * 1_000_000_000,
                },
            )
            .unwrap();
        assert_eq!(built.len(), 1);
        assert_eq!(built[0].close_ts_ns, thu_close);
        assert_eq!(TimeFrame::W1.decidable_ns(&built[0]), thu_close);

        // User-added Friday holiday on explicit NASDAQ: ends on Thursday with `build_with`,
        // while `build` without user holidays still waits until Saturday 12:00 UTC.
        let nq_opens = [
            "2027-04-12T13:30:00Z",
            "2027-04-13T13:30:00Z",
            "2027-04-14T13:30:00Z",
            "2027-04-15T13:30:00Z",
        ];
        let nq_bars = days("NASDAQ:AAPL", &nq_opens);
        let nq_close = nq_bars[3].close_ts_ns;
        let extra = ExtraDays::new(vec![ExtraDay {
            scope: HolidayScope::Nasdaq,
            date: NaiveDate::from_ymd_opt(2027, 4, 16).unwrap(),
            name: "User Friday".into(),
            session: None,
        }]);
        let nq_known = Known {
            from: Some(at("2027-04-12T00:00:00Z")),
            to: i64::MAX,
            now: nq_close + 60 * 1_000_000_000,
        };
        assert!(
            TimeFrame::W1
                .build(nq_bars.clone(), nq_known)
                .unwrap()
                .is_empty()
        );
        let nq_built = TimeFrame::W1.build_with(nq_bars, nq_known, &extra).unwrap();
        assert_eq!(nq_built.len(), 1);
        assert_eq!(
            TimeFrame::W1.decidable_ns_with(&nq_built[0], &extra),
            nq_close
        );

        // Crypto is unaffected even with a user-added US Sunday holiday.
        let btc_opens = ["2027-04-17T00:00:00Z"];
        let btc_bars = days("BTC-USD", &btc_opens);
        let btc_extra = ExtraDays::new(vec![ExtraDay {
            scope: HolidayScope::Us,
            date: NaiveDate::from_ymd_opt(2027, 4, 18).unwrap(),
            name: "Ignored for crypto".into(),
            session: None,
        }]);
        let btc_known = Known {
            from: Some(at("2027-04-12T00:00:00Z")),
            to: i64::MAX,
            now: at("2027-04-18T12:00:00Z"),
        };
        assert!(
            TimeFrame::W1
                .build_with(btc_bars, btc_known, &btc_extra)
                .unwrap()
                .is_empty()
        );
    }
}
