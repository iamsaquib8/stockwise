//! Looks for splits of the shares in the paper account.

use crate::waiting::fetch_dated_quote;
use crate::{MarketFeed, OddBar, VenueError, ensure_supported};
use chrono::NaiveDate;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::BTreeSet;
use std::time::Duration;
use stockwise_engine::{EngineError, PaperBackplane, SplitCheck, SplitOutcome};
use stockwise_types::{Bar, InstrumentId, Price, Split, SplitRatio};

const DAY_NS: i64 = 86_400 * 1_000_000_000;

/// No regular session is longer, with its closing auction.
const SESSION_NS: i64 = DAY_NS / 2;

/// A price this far outside the range of its own day was restated since.
const RESTATED: Decimal = dec!(1.2);

/// Longest a caller waits for this. The waiting orders have a time limit of their own.
const TIMEOUT: Duration = Duration::from_secs(10);
/// And for one share, so that it does not take the time of the others.
const ONE_TIMEOUT: Duration = Duration::from_secs(4);

/// What [`find`] found.
#[derive(Debug, Default)]
pub struct Found {
    /// Splits to book: a price of a new share is known.
    pub splits: Vec<Split>,
    /// Shares that need no other look until the next session.
    pub looked_up: Vec<InstrumentId>,
    /// Shares of which it is not known. Their orders must not meet a price now, which may be of new
    /// shares while the orders are for old ones.
    pub unsure: BTreeSet<InstrumentId>,
    /// Shares whose earlier prices were restated although no split is named, and from when on their prices
    /// are current.
    pub restated: Vec<(InstrumentId, i64)>,
    /// The newest price of those with an answer, and a moment in its session.
    pub prices: Vec<(InstrumentId, (Price, i64))>,
    /// Those of them whose price can be one of new shares, although no split is named.
    pub unclear: BTreeSet<InstrumentId>,
    /// Shares that took too long, or gave no answer that settles it. The next look begins with others.
    pub attempted: Vec<InstrumentId>,
    /// The first failure, for the user.
    pub failure: Option<String>,
}

impl Found {
    /// Correct the account. Returns what the user has to know.
    pub fn book(self, paper: &mut PaperBackplane, now_ns: i64) -> Result<Vec<String>, EngineError> {
        let mut notes = Vec::new();
        let mut unclear = self.unclear;
        for split in &self.splits {
            match paper.book_split(split, now_ns)? {
                SplitOutcome::Nothing => {}
                SplitOutcome::Booked(booked) => notes.push(booked.to_string()),
                SplitOutcome::Unclear(why) => {
                    unclear.insert(split.instrument.clone());
                    if !notes.contains(&why) {
                        notes.push(why);
                    }
                }
            }
        }
        for (id, from_ns) in &self.restated {
            paper.hide_prices_before(id, *from_ns)?;
        }
        for id in &self.attempted {
            paper.note_split_attempt(id, now_ns)?;
        }
        for id in self.unsure {
            paper.set_split_unknown(id);
        }
        for id in &self.looked_up {
            paper.note_split_check(id, now_ns)?;
        }
        // After the splits are booked: these are of new shares.
        for (id, (price, ts_ns)) in &self.prices {
            // Another program can have booked a split that this look did not see yet.
            let named = self.splits.iter().any(|split| split.instrument == *id);
            let old = |last: (i64, SplitRatio)| *ts_ns < last.0;
            if named || !paper.last_split(id)?.is_some_and(old) {
                paper.note_look_price(id, (*price, *ts_ns), !unclear.contains(id))?;
            }
        }
        Ok(notes)
    }
}

/// What is known of one share.
enum Look {
    /// Nothing new, or no split is named although earlier prices were restated by so much.
    None(Option<Decimal>),
    /// No split is named, and the day of the last seen price was left out, so nothing was compared.
    NotCompared(NaiveDate),
    Splits(Vec<Split>),
    /// There was a split, and the last price is still one of an old share.
    TooEarly,
}

/// Ask `feed` for splits of the shares in `checks`, for no longer than [`TIMEOUT`]. What was found until
/// then counts. `priced_ns` says when the newest known price of a share was made; without one the quote is
/// asked for.
pub async fn find(
    feed: &dyn MarketFeed,
    checks: &[SplitCheck],
    priced_ns: impl Fn(&InstrumentId) -> Option<i64> + Send,
    now_ns: i64,
    notes: &mut Vec<String>,
) -> Found {
    let until = tokio::time::Instant::now() + TIMEOUT;
    let mut found = Found::default();
    for (n, check) in checks.iter().enumerate() {
        let id = check.instrument.clone();
        if ensure_supported(&id).is_err() {
            // No feed has prices of it, so none names a split.
            found.looked_up.push(id);
            continue;
        }
        let shown = id.to_string();
        let shown = shown.trim_start_matches("AUTO:");
        let looking = look(feed, check, priced_ns(&id), now_ns);
        let own = until.min(tokio::time::Instant::now() + ONE_TIMEOUT);
        let looked = tokio::time::timeout_at(own, looking).await;
        if looked.is_err() && own < until {
            found.failure.get_or_insert_with(|| {
                format!(
                    "the price source is slow: it did not say in time whether {shown} was split, so waiting \
                     orders in it were not checked"
                )
            });
            found.attempted.push(id.clone());
            found.unsure.insert(id);
            continue;
        }
        let Ok(looked) = looked else {
            let left = &checks[n..];
            let others = match left.len() - 1 {
                0 => String::new(),
                1 => " and 1 other share".into(),
                others => format!(" and {others} other shares"),
            };
            found.failure.get_or_insert_with(|| {
                format!(
                    "the price source is slow: there was no time to look for splits of {shown}{others}, and waiting \
                     orders in them were not checked. The next look goes on there"
                )
            });
            found
                .unsure
                .extend(left.iter().map(|c| c.instrument.clone()));
            break;
        };
        let looked = looked.map(|(looked, newest, moved)| {
            if let (Some(newest), false) = (newest, matches!(looked, Look::TooEarly)) {
                found.prices.push((id.clone(), newest));
            }
            if matches!(looked, Look::None(Some(_)) | Look::NotCompared(_)) || moved {
                found.unclear.insert(id.clone());
            }
            looked
        });
        match looked {
            Ok(Look::Splits(mut splits)) => {
                found.splits.append(&mut splits);
                found.looked_up.push(id);
            }
            Ok(Look::TooEarly) => {
                found.attempted.push(id.clone());
                found.unsure.insert(id);
            }
            Ok(Look::None(restated)) => {
                if let Some(times) = restated {
                    notes.push(format!(
                        "the price feed now gives earlier prices of {shown} divided by about {times}, as after a split, but \
                         names no split. The ratio is not known, so no quantity was changed. Its waiting orders see only \
                         prices from now on. The position may show a profit or loss that never happened"
                    ));
                    let from_ns = priced_ns(&id).unwrap_or(now_ns);
                    found.restated.push((id.clone(), from_ns));
                }
                found.looked_up.push(id);
            }
            Ok(Look::NotCompared(day)) => {
                notes.push(format!(
                    "the prices of {shown} on {day} were left out, because nobody can have traded at them, so its earlier \
                     prices could not be compared. A split that the price feed does not name would not be noticed. Its \
                     waiting orders go on"
                ));
                found.looked_up.push(id);
            }
            // A share that is gone is spoken of where its price is missed.
            Err(VenueError::NotFound(_)) => found.looked_up.push(id),
            Err(e) => {
                found
                    .failure
                    .get_or_insert_with(|| format!("could not look for splits of {shown}: {e}"));
                found.attempted.push(id.clone());
                found.unsure.insert(id);
            }
        }
    }
    found
}

/// What is known of the share in `check`, with the newest price of its history, and whether the price of the last look
/// was restated without a split that is named.
async fn look(
    feed: &dyn MarketFeed,
    check: &SplitCheck,
    priced_ns: Option<i64>,
    now_ns: i64,
) -> Result<(Look, Option<(Price, i64)>, bool), VenueError> {
    let id = &check.instrument;
    let seen_ns = check.seen.map_or(check.since_ns, |(_, ts_ns)| ts_ns);
    let from = check.since_ns.min(seen_ns).saturating_sub(DAY_NS);
    let history = feed.fetch_history(id, "1d", from, now_ns).await?;
    let newest = history.bars.last();
    // Yahoo's daily bars end 24 hours after they open. This is after every trade of that session, and still one of its
    // times for `made_in`.
    let newest = newest.map(|bar| {
        let last_ns = bar.close_ts_ns.min(bar.open_ts_ns + SESSION_NS - 1);
        (bar.close, last_ns.min(now_ns))
    });
    let mut splits = history.splits;
    splits.retain(|s| s.ex_ns > check.since_ns && s.ex_ns <= now_ns);
    let Some(last) = splits.last() else {
        let look = match left_out(check.seen, &history.odd) {
            Some(day) => Look::NotCompared(day),
            None => Look::None(restated(check.seen, &history.bars)),
        };
        let moved = restated(check.looked, &history.bars).is_some();
        return Ok((look, newest, moved));
    };
    // Until the first trade in new shares, the last price is one of an old share.
    let priced = match priced_ns {
        Some(ts_ns) => Some(ts_ns),
        None => {
            let quote = fetch_dated_quote(feed, id, now_ns).await;
            quote.ok().map(|(tick, _)| tick.ts_ns)
        }
    };
    let look = if priced.is_some_and(|ts_ns| ts_ns >= last.ex_ns) {
        Look::Splits(splits)
    } else {
        Look::TooEarly
    };
    Ok((look, newest, false))
}

/// Whether a price from `ts_ns` was made in the session of the bar that opened at `open_ns`. Not by the UTC
/// day, because Sydney opens on the day before. Exactly midnight stands for a price without a time.
fn made_in(ts_ns: i64, open_ns: i64) -> bool {
    ts_ns.rem_euclid(DAY_NS) != 0 && (0..SESSION_NS).contains(&(ts_ns - open_ns))
}

/// The day of the price seen, when it is among the bars that were left out.
fn left_out(seen: Option<(Price, i64)>, odd: &[OddBar]) -> Option<NaiveDate> {
    let (_, ts_ns) = seen?;
    let same = |o: &&OddBar| o.left_out && made_in(ts_ns, o.open_ts_ns);
    odd.iter().find(same).map(|o| o.day)
}

/// By how much the price seen on a day differs from what the venue now gives for that day, when no
/// trade can explain it.
fn restated(seen: Option<(Price, i64)>, bars: &[Bar]) -> Option<Decimal> {
    let (price, ts_ns) = seen?;
    let bar = bars.iter().rfind(|b| made_in(ts_ns, b.open_ts_ns))?;
    let (price, low, high) = (
        price.as_decimal(),
        bar.low.as_decimal(),
        bar.high.as_decimal(),
    );
    let times = if price > high.checked_mul(RESTATED)? {
        price.checked_div(high)?
    } else if price.checked_mul(RESTATED)? < low {
        price.checked_div(low)?
    } else {
        return None;
    };
    Some(times.round_sf(2)?.normalize())
}
