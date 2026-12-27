//! What each holding was worth when the UTC day began, for the daily loss limit.

use crate::error::EngineError;
use crate::fill::first_price_ts_ns;
use crate::ledger::PortfolioLedger;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use stockwise_bus::{Clock, SimulatedClock, TzRule};
use stockwise_types::{
    Bar, Fill, InstrumentId, MarketEvent, Position, Price, SessionState, Tick, exchange_suffix,
};

const NS_PER_HOUR: i64 = 3_600 * 1_000_000_000;
pub(crate) const NS_PER_UTC_DAY: i64 = 24 * NS_PER_HOUR;

/// Some feeds end a bar one millisecond before the next one starts, others one nanosecond.
pub(crate) const BAR_END_SLACK_NS: i64 = 1_000_000;

/// A share that did not trade for this long counts as closed, or as not traded at all. Some free feeds
/// are 15 to 20 minutes late.
const QUIET_NS: i64 = NS_PER_HOUR / 2;

/// After the usual end of a session only a price as new as this shows that there is trading.
const FRESH_NS: i64 = 60 * 1_000_000_000;

/// Nothing trades in the regular session this soon after it ended.
const CLOSE_SETTLED_NS: i64 = 2 * NS_PER_HOUR;

/// How far a quote may be dated after the computer's clock before the clock counts as wrong.
pub(crate) const CLOCK_SKEW_NS: i64 = 2 * 60 * 1_000_000_000;

/// Compute the UTC calendar day bucket for a nanosecond epoch timestamp.
pub(crate) const fn utc_day_index(ts_ns: i64) -> i64 {
    ts_ns.div_euclid(NS_PER_UTC_DAY)
}

/// The day of the session that `ts_ns` falls in: the UTC day, except in Australia and New Zealand,
/// whose sessions run through midnight UTC.
pub(crate) fn session_day(instrument: &InstrumentId, ts_ns: i64) -> i64 {
    let after_dot = || Some(instrument.symbol().rsplit_once('.')?.1);
    let zone = match exchange_suffix(instrument.venue()).or_else(after_dot) {
        Some("AX") => TzRule::AuEastern,
        // Summer time does not matter: an hour more or less, the session stays within one day.
        Some("NZ") => TzRule::FixedMinutes(12 * 60),
        _ => return utc_day_index(ts_ns),
    };
    let utc = SimulatedClock::new(ts_ns).now_utc();
    let offset_secs = i64::from(zone.offset_at(utc).local_minus_utc());
    utc_day_index(ts_ns.saturating_add(offset_secs * 1_000_000_000))
}

/// The first moment after `ts_ns` that counts for a later [`session_day`].
pub(crate) fn next_session_day(instrument: &InstrumentId, ts_ns: i64) -> i64 {
    let day = session_day(instrument, ts_ns);
    let (mut same, mut later) = (ts_ns, ts_ns.saturating_add(2 * NS_PER_UTC_DAY));
    while later - same > 1 {
        let middle = same + (later - same) / 2;
        if session_day(instrument, middle) == day {
            same = middle;
        } else {
            later = middle;
        }
    }
    later
}

pub(crate) const fn day_start_ns(day: i64) -> i64 {
    day.saturating_mul(NS_PER_UTC_DAY)
}

/// `ts_ns`, moved into `day` if it lies outside it.
pub(crate) fn within_day(ts_ns: i64, day: i64) -> i64 {
    let start = day_start_ns(day);
    ts_ns.clamp(start, start.saturating_add(NS_PER_UTC_DAY - 1))
}

/// The day a bar's prices count for.
///
/// A daily bar belongs to the day it opened on, although Yahoo's ends 24 hours later. A shorter one
/// belongs to the day of its last moment, so one that ends at midnight still counts for the old
/// day, and one that crosses midnight for the new day.
fn bar_day(bar: &Bar) -> i64 {
    let (open, close) = (bar.open_ts_ns, bar.close_ts_ns);
    let last = if close.saturating_sub(open) >= NS_PER_UTC_DAY - BAR_END_SLACK_NS {
        close.saturating_add(BAR_END_SLACK_NS - NS_PER_UTC_DAY)
    } else {
        close.saturating_sub(1)
    };
    utc_day_index(last.max(open))
}

/// The day the prices of `event` count for.
pub(crate) fn event_day(event: &MarketEvent, now_ns: i64) -> i64 {
    match event {
        MarketEvent::Bar(bar) => bar_day(bar),
        _ => utc_day_index(now_ns),
    }
}

/// The day an order counts for. One decided on a bar that has just ended belongs to the bar's day,
/// so that the day's loss still counts at the close of a daily bar.
pub(crate) fn order_day(decided_on: Option<&MarketEvent>, now_ns: i64) -> i64 {
    match decided_on {
        Some(MarketEvent::Bar(bar)) if bar.close_ts_ns == now_ns => bar_day(bar),
        _ => utc_day_index(now_ns),
    }
}

/// The latest day before `today` on which the instrument can have traded, holidays not considered.
fn previous_session(instrument: &InstrumentId, today: i64) -> i64 {
    // Day 0 was a Thursday, so this is 0 on Mondays.
    let weekday = (today + 3).rem_euclid(7);
    match weekday {
        0 if !instrument.is_crypto_pair() => today - 3,
        6 if !instrument.is_crypto_pair() => today - 2,
        _ => today - 1,
    }
}

/// When trading in `instrument` was over before UTC day `today` began, holidays and early closes not
/// considered. The last price from then until midnight is what `today` began with.
///
/// `None` where the hours are not known here. Some of those markets trade through midnight UTC.
fn last_close(instrument: &InstrumentId, today: i64) -> Option<i64> {
    if instrument.is_crypto_pair() {
        // It never closes, so only a bar that ends at midnight will do.
        return Some(day_start_ns(today));
    }
    session_end(instrument, previous_session(instrument, today))
}

/// When regular trading in `instrument` ends on UTC day `day`, holidays and early closes not
/// considered. `None` where the hours are not known here.
fn session_end(instrument: &InstrumentId, day: i64) -> Option<i64> {
    let day = day_start_ns(day);
    let after = |ns: i64| Some(day.saturating_add(ns));
    if instrument.is_indian_market() {
        after(10 * NS_PER_HOUR)
    } else if instrument.is_us_listing() {
        let noon = SimulatedClock::new(day.saturating_add(12 * NS_PER_HOUR)).now_utc();
        let east_secs = TzRule::UsEastern.offset_at(noon).local_minus_utc();
        after(16 * NS_PER_HOUR - i64::from(east_secs) * 1_000_000_000)
    } else {
        None
    }
}

/// The earliest price that may fill an order sent at `now_ns` while its market is closed. The official
/// close is published some minutes after the session and still counts for it.
pub(crate) fn after_close(instrument: &InstrumentId, now_ns: i64) -> i64 {
    let settled = session_end(instrument, utc_day_index(now_ns))
        .filter(|_| !instrument.is_crypto_pair())
        .map(|end| (end, end.saturating_add(CLOSE_SETTLED_NS)));
    match settled {
        Some((end, settled)) if (end..settled).contains(&now_ns) => settled,
        _ => now_ns,
    }
}

/// What one unit was worth when UTC day `day` began, as told by a venue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartPrice {
    pub price: Price,
    /// Days since 1970, UTC.
    pub day: i64,
    /// When the quote was made that told it. After a split since then it is the price of an old share.
    pub made_ns: i64,
}

impl StartPrice {
    /// Read it from a quote fetched at `now_ns` and the previous close that came with it.
    ///
    /// The previous close is the close before the session the quote is from. If that session is
    /// today's, the day began at the previous close; if it ended before midnight, at the quote.
    /// `None` when neither is sure, and always for crypto, whose "previous close" is the price 24
    /// hours ago.
    #[must_use]
    pub fn from_quote(tick: &Tick, prev_close: Option<Price>, now_ns: i64) -> Option<Self> {
        let instrument = &tick.instrument;
        if instrument.is_crypto_pair() {
            return None;
        }
        let day = utc_day_index(now_ns);
        let close = last_close(instrument, day)?;
        // Outside regular trading venues differ in which close they call the previous one.
        let price = if tick.session != SessionState::Regular {
            return None;
        } else if utc_day_index(tick.ts_ns) == day {
            prev_close?
        } else if (close..day_start_ns(day)).contains(&tick.ts_ns) {
            tick.last
        } else {
            return None;
        };
        Some(Self {
            price,
            day,
            made_ns: tick.ts_ns,
        })
    }
}

/// When a quote was made, and what its day began at if that is sure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuoteDate {
    /// `None` for a price from outside regular trading, which is not a session's close.
    pub ts_ns: Option<i64>,
    pub start: Option<StartPrice>,
}

impl QuoteDate {
    /// See [`StartPrice::from_quote`].
    #[must_use]
    pub fn of(tick: &Tick, prev_close: Option<Price>, now_ns: i64) -> Self {
        Self {
            ts_ns: (tick.session == SessionState::Regular).then_some(tick.ts_ns),
            start: StartPrice::from_quote(tick, prev_close, now_ns),
        }
    }

    /// Whether an order for `instrument` sent at `now_ns` can trade at the price of this date. Not when
    /// the market is closed: the price is then left over from the last session. Coins trade always.
    #[must_use]
    pub fn is_tradable(&self, instrument: &InstrumentId, now_ns: i64) -> bool {
        if instrument.is_crypto_pair() {
            return true;
        }
        let ended = session_end(instrument, utc_day_index(now_ns)).is_some_and(|end| now_ns >= end);
        // India also trades for an hour on the evening of Diwali.
        let oldest = if ended { FRESH_NS } else { QUIET_NS };
        self.ts_ns
            .is_some_and(|ts| now_ns.saturating_sub(ts) <= oldest)
    }
}

/// One instrument's holding when the day began, and the cash its fills have moved since.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DayStart {
    /// As held when the day began.
    pub(crate) held: Position,
    /// Last price before the day began, if any was seen.
    pub(crate) price: Option<Price>,
    /// Whether `price` is sure to be the last one before the day began.
    pub(crate) known: bool,
    /// First price seen during the day. Only kept when the start is not known.
    pub(crate) first: Option<Price>,
    /// Cash received less cash paid for today's fills, fees included.
    pub(crate) flow: Decimal,
    /// `held` and `flow` as they would be if the fills from before today that were only booked today
    /// had been booked in time. The worse of the two results counts, so what such a fill gained
    /// before today does not hide a loss made today, and what it lost still counts.
    pub(crate) in_time: Option<(Position, Decimal)>,
    /// The clock was wrong, so what counts as today is not sure. Treated as a start that is not
    /// known, whatever `known` says.
    pub(crate) doubtful: bool,
    /// The same instrument counted from the later day the clock showed before. The worse of the
    /// two results counts, because either day can be the right one.
    pub(crate) later: Option<Box<DayStart>>,
}

impl DayStart {
    pub(crate) const fn new(held: Position, price: Option<(Price, bool)>) -> Self {
        let (price, known) = match price {
            Some((price, known)) => (Some(price), known),
            None => (None, false),
        };
        Self {
            held,
            price,
            known,
            first: None,
            flow: Decimal::ZERO,
            in_time: None,
            doubtful: false,
            later: None,
        }
    }

    /// Whether the result since the start of the day can only be bounded.
    pub(crate) fn unsure(&self) -> bool {
        let in_time = self.in_time.as_ref().map(|(held, _)| held);
        let holds = [Some(&self.held), in_time].into_iter().flatten();
        self.doubtful || (!self.known && holds.into_iter().any(|p| !p.net_qty().is_zero()))
    }

    /// Count cash paid to the holder today.
    pub(crate) fn add_cash(&mut self, cash: Decimal) -> Result<(), EngineError> {
        let in_time = self.in_time.as_mut().map(|(_, flow)| flow);
        for flow in [Some(&mut self.flow), in_time].into_iter().flatten() {
            *flow = flow
                .checked_add(cash)
                .ok_or(EngineError::Overflow("today's cash flow"))?;
        }
        match &mut self.later {
            Some(later) => later.add_cash(cash),
            None => Ok(()),
        }
    }

    /// Count a fill booked today and the cash it moved. `late` says that it is from before today.
    pub(crate) fn book(
        &mut self,
        fill: &Fill,
        cash_delta: Decimal,
        late: bool,
    ) -> Result<(), EngineError> {
        let add = |flow: Decimal| {
            flow.checked_add(cash_delta)
                .ok_or(EngineError::Overflow("today's cash flow"))
        };
        if late && self.in_time.is_none() {
            self.in_time = Some((self.held.clone(), self.flow));
        }
        if let Some((held, flow)) = &mut self.in_time {
            if late {
                held.apply_fill(fill)?;
            } else {
                *flow = add(*flow)?;
            }
        }
        self.flow = add(self.flow)?;
        match &mut self.later {
            Some(later) => later.book(fill, cash_delta, late),
            None => Ok(()),
        }
    }

    /// What `held`, the holding when the day began, was worth then.
    ///
    /// When that is not known, the worst case of what is: its cost, its last known price, however
    /// old, and the first price seen today. With the cost among them the loss is never less than
    /// the one since the purchase.
    fn value(&self, held: &Position) -> Result<Decimal, EngineError> {
        let at = |price: Price| held.checked_market_value(price);
        if let Some(price) = self.price
            && !self.unsure()
        {
            return Ok(at(price)?);
        }
        let mut worst = cost_of(held)?;
        for price in [self.price, self.first].into_iter().flatten() {
            worst = worst.max(at(price)?);
        }
        Ok(worst)
    }
}

/// What a holding is worth when it has neither gained nor lost since it was bought, fees included.
fn cost_of(position: &Position) -> Result<Decimal, EngineError> {
    if position.net_qty().is_zero() {
        return Ok(Decimal::ZERO);
    }
    let any = Price::try_new(Decimal::ONE)?;
    position
        .checked_market_value(any)?
        .checked_sub(position.checked_unrealized_pnl(any)?)
        .ok_or(EngineError::Overflow("position cost"))
}

/// Today's profit or loss on one instrument: its value now plus the cash its fills moved today,
/// less its value when the day began.
///
/// A holding whose start is not known, or that has no price now, may count as a loss but never as
/// a profit, which could hide the loss on another.
pub(crate) fn result_today(
    held: Option<&Position>,
    start: Option<&DayStart>,
    price: Option<Price>,
) -> Result<Decimal, EngineError> {
    let held = held.filter(|p| !p.net_qty().is_zero());
    let Some(start) = start else {
        return match held {
            Some(p) => result_today(held, Some(&DayStart::new(p.clone(), None)), price),
            None => Ok(Decimal::ZERO),
        };
    };
    let unsure = start.unsure();
    let worth = match (held, price, start.price) {
        (None, ..) => Decimal::ZERO,
        (Some(p), Some(price), _) => p.checked_market_value(price)?,
        (Some(p), None, Some(old)) if unsure => p.checked_market_value(old)?.min(cost_of(p)?),
        (Some(p), None, Some(old)) => p.checked_market_value(old)?,
        (Some(p), None, None) => cost_of(p)?,
    };
    let result = |held: &Position, flow: Decimal| {
        worth
            .checked_add(flow)
            .and_then(|v| v.checked_sub(start.value(held).ok()?))
            .ok_or(EngineError::Overflow("today's result"))
    };
    let mut worst = result(&start.held, start.flow)?;
    if let Some((held, flow)) = &start.in_time {
        worst = worst.min(result(held, *flow)?);
    }
    if unsure || (held.is_some() && price.is_none()) {
        worst = worst.min(Decimal::ZERO);
    }
    match start.later.as_deref() {
        Some(later) => Ok(worst.min(result_today(held, Some(later), price)?)),
        None => Ok(worst),
    }
}

/// A price and when it was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SeenPrice {
    pub(crate) price: Price,
    pub(crate) date: PriceDate,
}

/// When a price was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct PriceDate {
    /// UTC day it counts for. Not always that of `ts_ns`, see [`bar_day`].
    pub(crate) day: i64,
    pub(crate) ts_ns: i64,
}

impl PriceDate {
    pub(crate) const fn at(ts_ns: i64) -> Self {
        Self {
            day: utc_day_index(ts_ns),
            ts_ns,
        }
    }

    /// For a price made at `ts_ns` that was seen at `now_ns`. One dated later does not say when it
    /// was made.
    pub(crate) const fn seen_at(ts_ns: i64, now_ns: i64) -> Self {
        if ts_ns > now_ns {
            Self::unknown(utc_day_index(now_ns))
        } else {
            Self::at(ts_ns)
        }
    }

    /// For a price first seen on `day` that may be older, or is not a close. [`begins`] never takes a
    /// price from exactly midnight for one that a day began with.
    pub(crate) const fn unknown(day: i64) -> Self {
        Self {
            day,
            ts_ns: day_start_ns(day),
        }
    }
}

/// Whether a price made at `date` is sure to be what `day` began with.
fn begins(instrument: &InstrumentId, date: PriceDate, day: i64) -> bool {
    date.day < day
        && date.ts_ns > day_start_ns(date.day)
        && last_close(instrument, day)
            .is_some_and(|close| date.ts_ns >= close.saturating_sub(BAR_END_SLACK_NS))
}

/// Notices when a new UTC day begins and values the holdings at the last prices before it.
#[derive(Debug, Clone, Default)]
pub(crate) struct TradingDay {
    /// The day the ledger's figures are for. It never goes back.
    pub(crate) day: Option<i64>,
    pub(crate) seen: BTreeMap<InstrumentId, SeenPrice>,
    /// Every price there is has been given, as in a backtest, so the last one is always right.
    /// Otherwise one from before the last close may have missed a move.
    pub(crate) complete: bool,
}

impl TradingDay {
    /// Begin `day` if it is later than the current one. Call it before the day's first price.
    pub(crate) fn start(&mut self, ledger: &mut PortfolioLedger, day: i64) {
        if self.day.is_some_and(|current| day > current) {
            ledger.start_day(|instrument| self.price_before(instrument, day));
        }
        self.day = self.day.max(Some(day));
    }

    /// Doubt the times that `now_ns` has not reached yet, so that any price replaces theirs.
    pub(crate) fn doubt_after(&mut self, now_ns: i64) {
        for seen in self.seen.values_mut().filter(|s| s.date.ts_ns > now_ns) {
            seen.date = PriceDate::unknown(i64::MIN);
        }
    }

    /// The last price from before `day`, and whether it is sure to be what the day began with.
    pub(crate) fn price_before(
        &self,
        instrument: &InstrumentId,
        day: i64,
    ) -> Option<(Price, bool)> {
        let seen = self.seen.get(instrument)?;
        if !self.complete && seen.date.day >= day {
            return None;
        }
        let known = self.complete || begins(instrument, seen.date, day);
        Some((seen.price, known))
    }

    /// When the first and the last price of `event` were made, by its own time.
    pub(crate) fn dates(&self, event: &MarketEvent, now_ns: i64) -> [PriceDate; 2] {
        let day = event_day(event, now_ns);
        if self.complete {
            return [PriceDate { day, ts_ns: now_ns }; 2];
        }
        match event {
            MarketEvent::Bar(bar) => [bar.open_ts_ns, bar.close_ts_ns].map(|ts_ns| PriceDate {
                day,
                ts_ns: ts_ns.min(now_ns),
            }),
            _ => {
                let date = PriceDate::seen_at(first_price_ts_ns(event), now_ns);
                // A price from before or after regular trading is not that session's close.
                let regular = !matches!(event, MarketEvent::Tick(tick)
                    if tick.session != SessionState::Regular);
                [if regular {
                    date
                } else {
                    PriceDate::unknown(date.day)
                }; 2]
            }
        }
    }

    /// Whether a fill made at `ts_ns` is from before today, as one on an old bar can be.
    pub(crate) fn is_late(&self, ts_ns: i64) -> bool {
        !self.complete && self.day.is_some_and(|today| utc_day_index(ts_ns) < today)
    }

    /// Note a market price made at `date`.
    pub(crate) fn see(
        &mut self,
        ledger: &mut PortfolioLedger,
        instrument: &InstrumentId,
        price: Price,
        date: PriceDate,
    ) {
        match self.day {
            Some(today) if date.day == today => ledger.see_first_price(instrument, price),
            // With different opening hours, a bar can open before another's of the day before closes.
            Some(today) if self.complete && date.day < today => {
                ledger.set_start_price(instrument, price, true);
            }
            Some(today) if !self.complete && begins(instrument, date, today) => {
                ledger.set_start_price(instrument, price, false);
            }
            _ => {}
        }
        let new = SeenPrice { price, date };
        match self.seen.get_mut(instrument) {
            Some(old) if old.date > date => {}
            Some(old) => *old = new,
            None => {
                self.seen.insert(instrument.clone(), new);
            }
        }
    }
}
