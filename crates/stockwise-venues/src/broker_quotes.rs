//! Quotes from the user's own broker, with the free sources behind it. OpenAlgo is the first broker.
//!
//! Only [`MarketFeed::fetch_quote_and_source`](crate::MarketFeed::fetch_quote_and_source) and
//! [`MarketFeed::fetch_book`](crate::MarketFeed::fetch_book) (for NSE and BSE shares) use them,
//! which commands that show prices or depth call. Orders, `run` and the desk ask the free sources
//! as before: OpenAlgo does not say when a price or book was made, so nothing could tell that it
//! is too old.

use crate::brokers::openalgo::{self, OpenAlgoVenue};
use crate::instruments::exchange_and_ticker;
use crate::sources;
use crate::{VenueError, http::now_ts_ns};
use chrono::{DateTime, Datelike, NaiveTime, Weekday};
use std::fmt;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};
use stockwise_bus::TzRule;
use stockwise_types::{InstrumentId, OrderBookL2, Price, Tick};

/// Between the starts of two requests. OpenAlgo allows 10, 50 or 100 a second, depending on its version
/// and settings, and this keeps to the smallest with some room.
const PACE: Duration = Duration::from_millis(125);
/// A free source answers sooner than a server that takes longer than this.
const PATIENCE: Duration = Duration::from_secs(3);
/// How long the server is left alone after it has failed as a whole.
const PAUSE: Duration = Duration::from_secs(60);
/// Default age threshold after which a Yahoo `.NS`/`.BO` quote is considered stale and eligible
/// for OpenAlgo fallback (3 calendar days, covering normal weekends).
pub const STALE_QUOTE_NS: i64 = 3 * 86_400 * 1_000_000_000;

/// Whether a quote timestamp is stale relative to `now_ns` for the given `max_age_ns`.
#[must_use]
pub fn is_stale_quote(tick: &Tick, now_ns: i64, max_age_ns: i64) -> bool {
    tick.ts_ns <= 0 || now_ns.saturating_sub(tick.ts_ns) > max_age_ns
}

/// A quote and where it is from.
#[derive(Debug, Clone)]
pub struct Quoted {
    pub tick: Tick,
    /// The price its change is measured from.
    pub prev: Option<Price>,
    /// The source, for machines.
    pub source: String,
    /// Why it is not the source that the user chose.
    pub note: Option<String>,
}

#[derive(Default)]
struct State {
    /// When the next request may start.
    next: Option<Instant>,
    /// Until when the server is left alone, and why.
    down: Option<(Instant, String)>,
    /// The last reason why a free source answered instead.
    problem: Option<String>,
}

/// The user's OpenAlgo server as a source of quotes for NSE and BSE shares. It only reads.
pub struct BrokerQuotes {
    /// `Err` says why the server cannot be asked at all.
    server: Result<OpenAlgoVenue, String>,
    state: Mutex<State>,
}

impl fmt::Debug for BrokerQuotes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BrokerQuotes")
            .field("server", &self.server)
            .finish_non_exhaustive()
    }
}

/// The time to put on a price that comes without one: now while NSE and BSE trade, else the end of the last
/// session on a weekday. A price of Friday must not look like one of Sunday. Holidays are not known here.
fn made_at(now_ns: i64) -> i64 {
    let zone = TzRule::FixedMinutes(330);
    let local = zone.local_at(DateTime::from_timestamp_nanos(now_ns));
    let at = |hour, minute| NaiveTime::from_hms_opt(hour, minute, 0).unwrap_or_default();
    let open = |day: &chrono::NaiveDate| !matches!(day.weekday(), Weekday::Sat | Weekday::Sun);
    let today = local.date_naive();
    if open(&today) && (at(9, 15)..at(15, 30)).contains(&local.time()) {
        return now_ns;
    }
    let ended = local.time() >= at(15, 30);
    let mut days = today.iter_days().rev().skip(usize::from(!ended));
    let end = days
        .find(open)
        .and_then(|day| {
            day.and_time(at(15, 30))
                .and_local_timezone(*local.offset())
                .single()
        })
        .and_then(|end| end.timestamp_nanos_opt());
    end.unwrap_or(now_ns).min(now_ns)
}

impl BrokerQuotes {
    /// `Err` is the reason why there is no server to ask, which is then told instead.
    #[must_use]
    pub fn new(server: Result<OpenAlgoVenue, String>) -> Self {
        Self {
            server,
            state: Mutex::default(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether the broker is asked for `instrument`: NSE and BSE shares, not indices.
    #[must_use]
    pub fn serves(&self, instrument: &InstrumentId) -> bool {
        !instrument.symbol().starts_with('^')
            && exchange_and_ticker(openalgo::ID, instrument).is_ok()
    }

    /// Why a free source answered the last time that this one could not. `None` when it never failed.
    #[must_use]
    pub fn problem(&self) -> Option<String> {
        self.state().problem.clone()
    }

    /// How much longer than usual quotes of `shares` can take.
    #[must_use]
    pub fn extra_time(shares: usize) -> Duration {
        PATIENCE + PACE * u32::try_from(shares).unwrap_or(u32::MAX)
    }

    /// The broker's quote. `Err` is why there is none, in a few words, or `None` when the broker only does not
    /// have the share.
    pub(crate) async fn quote(
        &self,
        instrument: &InstrumentId,
    ) -> Result<(Tick, Option<Price>), Option<String>> {
        let answer = self.ask(instrument).await;
        if let Err(Some(why)) = &answer {
            self.state().problem = Some(why.clone());
        }
        answer
    }

    /// The broker's Level-2 order book for an NSE or BSE share. Never caches or returns stale levels.
    pub(crate) async fn book(
        &self,
        instrument: &InstrumentId,
        depth: usize,
    ) -> Result<OrderBookL2, VenueError> {
        let server = self.server.as_ref().map_err(|why| {
            self.state().problem = Some(why.clone());
            VenueError::Rejected {
                venue: openalgo::ID.into(),
                reason: why.clone(),
            }
        })?;
        if let Err(why) = self.wait_turn().await {
            self.state().problem = Some(why.clone());
            return Err(VenueError::Disconnected(why));
        }
        let asked = tokio::time::timeout(PATIENCE, server.depth(instrument, depth)).await;
        let error = match asked {
            Ok(Ok(book)) => return Ok(book),
            Ok(Err(error)) => error,
            Err(_) => VenueError::Timeout(openalgo::ID.into()),
        };
        if sources::failed(&error) {
            let why = openalgo::plain(&error);
            let mut state = self.state();
            state.problem = Some(why.clone());
            if openalgo::is_down(&error) {
                state.down = Some((Instant::now() + PAUSE, why));
            }
        }
        Err(error)
    }

    async fn wait_turn(&self) -> Result<(), String> {
        let down = |state: &State| {
            state
                .down
                .as_ref()
                .filter(|(until, _)| Instant::now() < *until)
                .map(|(_, why)| why.clone())
        };
        let wait = {
            let mut state = self.state();
            if let Some(why) = down(&state) {
                return Err(why);
            }
            let now = Instant::now();
            let turn = state.next.map_or(now, |next| next.max(now));
            state.next = Some(turn + PACE);
            turn - now
        };
        tokio::time::sleep(wait).await;
        // It can have failed for another share meanwhile.
        if let Some(why) = down(&self.state()) {
            return Err(why);
        }
        Ok(())
    }

    async fn ask(
        &self,
        instrument: &InstrumentId,
    ) -> Result<(Tick, Option<Price>), Option<String>> {
        let server = self.server.as_ref().map_err(|why| Some(why.clone()))?;
        self.wait_turn().await.map_err(Some)?;
        let asked = tokio::time::timeout(PATIENCE, server.quote(instrument)).await;
        let error = match asked {
            Ok(Ok((mut tick, prev))) => {
                tick.ts_ns = made_at(now_ts_ns());
                return Ok((tick, prev));
            }
            Ok(Err(error)) => error,
            Err(_) => VenueError::Timeout(openalgo::ID.into()),
        };
        if !sources::failed(&error) {
            return Err(None);
        }
        let why = openalgo::plain(&error);
        if openalgo::is_down(&error) {
            self.state().down = Some((Instant::now() + PAUSE, why.clone()));
        }
        Err(Some(why))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_price_without_a_time_is_never_newer_than_its_session() {
        let ns = |at: &str| {
            let at = DateTime::parse_from_rfc3339(at).unwrap();
            at.timestamp_nanos_opt().unwrap()
        };
        for (now, made) in [
            // Thursday 24 December 2026, while the market is open.
            ("2026-12-24T11:00:00+05:30", "2026-12-24T11:00:00+05:30"),
            ("2026-12-24T15:29:59+05:30", "2026-12-24T15:29:59+05:30"),
            ("2026-12-24T15:30:00+05:30", "2026-12-24T15:30:00+05:30"),
            ("2026-12-24T21:00:00+05:30", "2026-12-24T15:30:00+05:30"),
            // Before it opens the price is yesterday's.
            ("2026-12-24T09:14:00+05:30", "2026-12-23T15:30:00+05:30"),
            // Sunday, and Monday morning.
            ("2026-12-27T14:00:00+05:30", "2026-12-25T15:30:00+05:30"),
            ("2026-12-28T08:00:00+05:30", "2026-12-25T15:30:00+05:30"),
        ] {
            assert_eq!(made_at(ns(now)), ns(made), "{now}");
        }
    }
}
