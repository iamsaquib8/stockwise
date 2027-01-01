//! Which prices belong to one period of a backtest: a day for daily bars.
//!
//! Coins have a price on every day, shares do not. When both are in one test, a day on which only coins
//! traded still gets a value, so that a fall on a weekend is seen. It is no period of its own for Sharpe
//! ratios and the like: shares stand still on it, so such days would make the result look smoother than it is.
//! What the coins did on them counts in the next period in which shares trade.

use crate::fill::first_price_ts_ns;
use crate::session::ends_of_time;
use std::iter::once;
use stockwise_types::{InstrumentId, MarketEvent};

/// Whether `event` counts for the calendar of a test that has `coins_and_shares`.
pub(crate) fn sets_calendar(event: &MarketEvent, coins_and_shares: bool) -> bool {
    !(coins_and_shares && event.instrument().is_crypto_pair())
}

/// Whether both coins and something else are among `ids`.
pub(crate) fn has_coins_and_shares<'a>(ids: impl IntoIterator<Item = &'a InstrumentId>) -> bool {
    let (mut coins, mut shares) = (false, false);
    ids.into_iter().any(|id| {
        let coin = id.is_crypto_pair();
        coins |= coin;
        shares |= !coin;
        coins && shares
    })
}

/// Whether `event` belongs to the period that ends at `end_ns`: it ends then too, or began before. The
/// daily bars of two symbols can end at different times, when one was saved on a day that closed early.
fn same_period(event: &MarketEvent, end_ns: i64) -> bool {
    event.ts_ns() == end_ns || first_price_ts_ns(event) < end_ns
}

/// For each of `events`, which are in the order of time, whether a new value of the account begins with it.
/// The bars of one day arrive one symbol after the other, and only after the last one is every price of that
/// day in.
pub(crate) fn value_starts(events: &[&MarketEvent]) -> Vec<bool> {
    if has_coins_and_shares(events.iter().map(|e| e.instrument())) {
        // The day of a coin and the session of a share overlap in part, so a bar can begin before the last one
        // of the period before has ended. Here the first one to end decides.
        let ends = ends_of_time(events.iter().copied());
        return once(true).chain(ends).take(events.len()).collect();
    }
    let mut end_ns: Option<i64> = None;
    let starts = events.iter().map(|event| {
        let new = end_ns.is_none_or(|end_ns| !same_period(event, end_ns));
        end_ns = end_ns.max(Some(event.ts_ns()));
        new
    });
    starts.collect()
}

/// The times of the values on which only coins had a price, in a test that also has shares.
pub(crate) fn coins_only(events: &[&MarketEvent], starts: &[bool]) -> Vec<i64> {
    let both = has_coins_and_shares(events.iter().map(|e| e.instrument()));
    let mut out = Vec::new();
    if !both {
        return out;
    }
    let mut shares = true;
    let mut at_ns = 0;
    for (event, new) in events.iter().zip(starts) {
        if *new {
            if !shares {
                out.push(at_ns);
            }
            (shares, at_ns) = (false, event.ts_ns());
        }
        shares |= sets_calendar(event, both);
        at_ns = at_ns.max(event.ts_ns());
    }
    if !shares {
        out.push(at_ns);
    }
    out
}

/// Where each new period begins. The bars of one day share one. Days on which only coins traded belong to the
/// one before.
pub(crate) fn period_starts(events: &[MarketEvent]) -> Vec<usize> {
    let all: Vec<&MarketEvent> = events.iter().collect();
    let both = has_coins_and_shares(all.iter().map(|e| e.instrument()));
    let mut starts: Vec<usize> = Vec::new();
    let mut begins = 0;
    for (i, (event, new)) in all.iter().zip(value_starts(&all)).enumerate() {
        if new {
            begins = i;
        }
        if sets_calendar(event, both) && starts.last().is_none_or(|last| *last < begins) {
            starts.push(begins);
        }
    }
    if let Some(first) = starts.first_mut() {
        *first = 0;
    }
    starts
}
