//! What each holding was worth when the UTC day began, for the daily loss limit.

use crate::error::EngineError;
use crate::ledger::PortfolioLedger;
use crate::sizing::is_crypto;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use stockwise_types::{Bar, InstrumentId, MarketEvent, Position, Price};

const NS_PER_UTC_DAY: i64 = 86_400 * 1_000_000_000;

/// Some feeds end a bar one millisecond before the next one starts, others one nanosecond.
pub(crate) const BAR_END_SLACK_NS: i64 = 1_000_000;

/// Compute the UTC calendar day bucket for a nanosecond epoch timestamp.
pub(crate) const fn utc_day_index(ts_ns: i64) -> i64 {
    ts_ns.div_euclid(NS_PER_UTC_DAY)
}

/// `ts_ns`, moved into `day` if it lies outside it.
pub(crate) fn within_day(ts_ns: i64, day: i64) -> i64 {
    let start = day.saturating_mul(NS_PER_UTC_DAY);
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
        0 if !is_crypto(instrument) => today - 3,
        6 if !is_crypto(instrument) => today - 2,
        _ => today - 1,
    }
}

/// One instrument's holding when the day began, and the cash its fills have moved since.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DayStart {
    /// As held when the day began.
    pub(crate) held: Position,
    /// Last price before the day began, if any was seen.
    pub(crate) price: Option<Price>,
    /// Whether `price` is recent enough to stand for the start of the day.
    pub(crate) known: bool,
    /// First price seen during the day. Only kept when the start is not known.
    pub(crate) first: Option<Price>,
    /// Cash received less cash paid for today's fills, fees included.
    pub(crate) flow: Decimal,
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
        }
    }

    /// Whether the result since the start of the day can only be bounded.
    pub(crate) fn unsure(&self) -> bool {
        !self.known && !self.held.net_qty().is_zero()
    }

    /// What the holding was worth when the day began.
    ///
    /// When that is not known, the worst case of what is: its cost, its last known price, however
    /// old, and the first price seen today. With the cost among them the loss is never less than
    /// the one since the purchase.
    fn value(&self) -> Result<Decimal, EngineError> {
        let at = |price: Price| self.held.checked_market_value(price);
        if let Some(price) = self.price
            && !self.unsure()
        {
            return Ok(at(price)?);
        }
        let mut worst = cost_of(&self.held)?;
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
    let known = start.filter(|s| !s.unsure()).and_then(|s| s.price);
    let old = start.and_then(|s| s.price);
    let worth = match (held, price.or(known), old) {
        (None, ..) => Decimal::ZERO,
        (Some(p), Some(price), _) => p.checked_market_value(price)?,
        (Some(p), None, Some(old)) => p.checked_market_value(old)?.min(cost_of(p)?),
        (Some(p), None, None) => cost_of(p)?,
    };
    let (began, flow, sure) = match (start, held) {
        (Some(s), _) => (s.value()?, s.flow, !s.unsure()),
        (None, Some(p)) => (cost_of(p)?, Decimal::ZERO, false),
        (None, None) => return Ok(Decimal::ZERO),
    };
    let result = worth
        .checked_add(flow)
        .and_then(|v| v.checked_sub(began))
        .ok_or(EngineError::Overflow("today's result"))?;
    if sure && (held.is_none() || price.is_some()) {
        Ok(result)
    } else {
        Ok(result.min(Decimal::ZERO))
    }
}

/// A price and when it was seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SeenPrice {
    pub(crate) price: Price,
    /// UTC day it counts for, see [`event_day`].
    pub(crate) day: i64,
    pub(crate) ts_ns: i64,
}

/// Notices when a new UTC day begins and values the holdings at the last prices before it.
#[derive(Debug, Clone, Default)]
pub(crate) struct TradingDay {
    /// The day the ledger's figures are for. It never goes back.
    pub(crate) day: Option<i64>,
    pub(crate) seen: BTreeMap<InstrumentId, SeenPrice>,
    /// Every price there is has been given, as in a backtest, so the last one is always right.
    /// Otherwise one from before the previous session may have missed a move.
    pub(crate) complete: bool,
}

impl TradingDay {
    /// Begin `day` if it is later than the current one. Call it before the day's first price.
    pub(crate) fn start(&mut self, ledger: &mut PortfolioLedger, day: i64) {
        if self.day.is_some_and(|current| day > current) {
            ledger.start_day(|instrument| {
                let seen = self.seen.get(instrument)?;
                let known = self.complete || seen.day >= previous_session(instrument, day);
                Some((seen.price, known))
            });
        }
        self.day = self.day.max(Some(day));
    }

    /// Note a market price that counts for `day`.
    pub(crate) fn see(
        &mut self,
        ledger: &mut PortfolioLedger,
        instrument: &InstrumentId,
        price: Price,
        day: i64,
        ts_ns: i64,
    ) {
        if self.day == Some(day) {
            ledger.see_first_price(instrument, price);
        }
        let new = SeenPrice { price, day, ts_ns };
        match self.seen.get_mut(instrument) {
            Some(old) if (old.day, old.ts_ns) > (day, ts_ns) => {}
            Some(old) => *old = new,
            None => {
                self.seen.insert(instrument.clone(), new);
            }
        }
    }
}
