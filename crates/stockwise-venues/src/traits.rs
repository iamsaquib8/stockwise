//! Venue error types, reconnection policy, and core `MarketFeed` / `ExecutionVenue` traits.

use crate::backup::Backup;
use crate::broker_quotes::{BrokerQuotes, Quoted};
use crate::feeds::route_venue;
use crate::http::{map_reqwest_error, now_ts_ns, read_checked_body};
use crate::secrets::SecretError;
use async_trait::async_trait;
use chrono::{DateTime, NaiveDate};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use stockwise_types::{
    Bar, Dividend, ExecutionEvent, InstrumentId, Money, OrderBookL2, OrderIntent, Position, Price,
    Split, Tick,
};
use thiserror::Error;

/// Unified typed error boundary for all market-data feeds and execution venues.
#[derive(Debug, Error)]
pub enum VenueError {
    /// Required venue credentials are missing, empty, or placeholders.
    #[error("authentication missing for {0}")]
    AuthMissing(String),

    /// Transport or non-success HTTP status error.
    #[error("http error: {0}")]
    Http(String),

    /// The venue itself answered that it has no such symbol.
    #[error("not found: {0}")]
    NotFound(String),

    /// Response payload failed structural or numeric parsing.
    #[error("parse error: {0}")]
    Parse(String),

    /// Venue rejected the request with HTTP 429 or explicit throttling.
    #[error("rate limited by {venue} (retry_after_ms={retry_after_ms:?})")]
    RateLimited {
        /// Venue identifier that throttled the request.
        venue: String,
        /// Optional server-provided retry delay in milliseconds.
        retry_after_ms: Option<u64>,
    },

    /// Persistent connection or socket endpoint is unreachable or closed.
    #[error("disconnected: {0}")]
    Disconnected(String),

    /// Venue explicitly rejected an order or request.
    #[error("rejected by {venue}: {reason}")]
    Rejected {
        /// Venue identifier that rejected the request.
        venue: String,
        /// Human-readable rejection reason (never contains secrets).
        reason: String,
    },

    /// Requested operation is not supported by this venue.
    #[error("unsupported: {0}")]
    Unsupported(String),

    /// Request or socket operation timed out.
    #[error("timeout: {0}")]
    Timeout(String),

    /// Underlying secret store failure.
    #[error(transparent)]
    Secret(#[from] SecretError),
}

/// Deterministic exponential backoff policy for reconnecting streams and polling loops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconnectPolicy {
    /// Delay after the first failure (attempt `0`) in milliseconds.
    pub base_delay_ms: u64,
    /// Upper bound on backoff delay in milliseconds.
    pub max_delay_ms: u64,
    /// Optional cap on consecutive retry attempts before giving up.
    pub max_attempts: Option<u32>,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            base_delay_ms: 500,
            max_delay_ms: 30_000,
            max_attempts: None,
        }
    }
}

impl ReconnectPolicy {
    /// Create a custom deterministic backoff policy.
    #[must_use]
    pub const fn new(base_delay_ms: u64, max_delay_ms: u64, max_attempts: Option<u32>) -> Self {
        Self {
            base_delay_ms,
            max_delay_ms,
            max_attempts,
        }
    }

    /// Compute the deterministic exponential delay for zero-based `attempt`:
    /// `min(base_delay_ms * 2^attempt, max_delay_ms)`.
    #[must_use]
    pub fn delay_for_attempt(&self, attempt: u32) -> Duration {
        let shift = attempt.min(63);
        let multiplier = 1_u64 << shift;
        let scaled = self.base_delay_ms.saturating_mul(multiplier);
        Duration::from_millis(scaled.min(self.max_delay_ms))
    }

    /// Returns `true` when another retry is permitted after `attempt` failures.
    #[must_use]
    pub fn should_retry(&self, attempt: u32) -> bool {
        match self.max_attempts {
            Some(max) => attempt < max,
            None => true,
        }
    }
}

const HISTORY_RETRY: ReconnectPolicy = ReconnectPolicy::new(500, 8_000, Some(4));
const MAX_RETRY_WAIT: Duration = Duration::from_secs(30);

/// Send one history request, backing off on 429, 5xx and slow answers, then wait `pace` so that
/// paging stays under the venue's rate limit.
pub(crate) async fn get_paced(
    venue: &str,
    request: reqwest::RequestBuilder,
    pace: Duration,
) -> Result<String, VenueError> {
    let mut attempt = 0;
    loop {
        let sent = request
            .try_clone()
            .ok_or_else(|| VenueError::Http(format!("{venue}: request cannot be retried")))?
            .send()
            .await;
        let response = match sent {
            // A slow answer is worth another try; a refused or unknown host is not.
            Err(e) if e.is_timeout() && HISTORY_RETRY.should_retry(attempt) => {
                tokio::time::sleep(HISTORY_RETRY.delay_for_attempt(attempt)).await;
                attempt += 1;
                continue;
            }
            other => other.map_err(|e| map_reqwest_error(venue, e))?,
        };
        let status = response.status();
        if (status.as_u16() == 429 || status.is_server_error())
            && HISTORY_RETRY.should_retry(attempt)
        {
            let wait = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse().ok())
                .map_or_else(
                    || HISTORY_RETRY.delay_for_attempt(attempt),
                    Duration::from_secs,
                );
            tokio::time::sleep(wait.min(MAX_RETRY_WAIT)).await;
            attempt += 1;
            continue;
        }
        let body = read_checked_body(venue, response).await?;
        tokio::time::sleep(pace).await;
        return Ok(body);
    }
}

/// Sort, keep the range, drop duplicates and the bar still forming.
pub(crate) fn finished_in_range(mut bars: Vec<Bar>, from_ns: i64, to_ns: i64) -> Vec<Bar> {
    let now = now_ts_ns();
    bars.retain(|b| b.open_ts_ns >= from_ns && b.open_ts_ns <= to_ns && b.close_ts_ns <= now);
    bars.sort_by_key(|b| b.open_ts_ns);
    bars.dedup_by_key(|b| b.open_ts_ns);
    bars
}

/// [`finished_in_range`] for the odd ones.
pub(crate) fn finished_odd_in_range(mut odd: Vec<OddBar>, from_ns: i64, to_ns: i64) -> Vec<OddBar> {
    let now = now_ts_ns();
    odd.retain(|b| b.open_ts_ns >= from_ns && b.open_ts_ns <= to_ns && b.close_ts_ns <= now);
    odd.sort_by_key(|b| b.open_ts_ns);
    odd.dedup_by_key(|b| b.open_ts_ns);
    odd
}

/// Answer of [`MarketFeed::fetch_history`].
#[derive(Debug, Clone, Default)]
pub struct History {
    pub bars: Vec<Bar>,
    pub dividends: Vec<Dividend>,
    /// Splits and bonus issues that took effect in the range, with daily bars of venues that name them.
    pub splits: Vec<Split>,
    /// The newest daily bar, when its session is over but the venue has not published the official
    /// close: it closes at the venue's last price of that session. Not to be saved.
    pub unofficial: Option<Bar>,
    /// Start and end of the regular session that is running, or of the last or next one, for daily
    /// bars of venues that say so. The bars may have other hours: this can be a half day.
    pub hours: Option<(i64, i64)>,
    /// Bars whose open or close lies outside their own low and high.
    pub odd: Vec<OddBar>,
}

/// A bar whose open or close, as the venue gave it, lies outside its own low and high.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OddBar {
    pub open_ts_ns: i64,
    pub close_ts_ns: i64,
    /// The day it is of, where the market is.
    pub day: NaiveDate,
    /// Nobody can have traded at that price, so the bar is not among the others. Otherwise it is, and
    /// its low or high was moved to that price.
    pub left_out: bool,
    /// Its close as the venue gave it, when known. The next day can repeat it.
    pub close: Option<Decimal>,
}

impl OddBar {
    /// `offset_secs` is how far the market's clock is ahead of UTC.
    #[must_use]
    pub fn new(open_ts_ns: i64, close_ts_ns: i64, offset_secs: i64, left_out: bool) -> Self {
        let local = open_ts_ns.saturating_add(offset_secs.saturating_mul(1_000_000_000));
        Self {
            open_ts_ns,
            close_ts_ns,
            day: DateTime::from_timestamp_nanos(local).date_naive(),
            left_out,
            close: None,
        }
    }
}

/// Normalized market-data feed producing exact-`Decimal` ticks, bars, and L2 books.
#[async_trait]
pub trait MarketFeed: Send + Sync {
    /// Venue identifier (e.g. `"binance"`, `"coinbase"`, `"yahoo"`, `"keyless_quotes"`).
    fn id(&self) -> &str;

    /// Fetch the latest top-of-book / last quote for `instrument`.
    async fn fetch_quote(&self, instrument: &InstrumentId) -> Result<Tick, VenueError>;

    /// [`Self::fetch_quote`] plus the price its change is measured from: the previous
    /// session's close, or for round-the-clock crypto venues the price 24 hours ago.
    /// `None` when the venue does not say.
    async fn fetch_quote_with_prev_close(
        &self,
        instrument: &InstrumentId,
    ) -> Result<(Tick, Option<Price>), VenueError> {
        Ok((self.fetch_quote(instrument).await?, None))
    }

    /// [`Self::fetch_quote_with_prev_close`] for a command that shows the price and its source, and never
    /// books anything. Only here can the user's own broker answer.
    async fn fetch_quote_and_source(
        &self,
        instrument: &InstrumentId,
    ) -> Result<Quoted, VenueError> {
        let (tick, prev) = self.fetch_quote_with_prev_close(instrument).await?;
        Ok(Quoted {
            tick,
            prev,
            source: route_venue(instrument).to_string(),
            note: None,
        })
    }

    /// Set when the user's own broker is asked first.
    fn broker(&self) -> Option<&BrokerQuotes> {
        None
    }

    /// Fetch up to `limit` historical OHLCV bars at `resolution` (`1m`, `5m`, `15m`, `1h`, `1d`).
    async fn fetch_bars(
        &self,
        instrument: &InstrumentId,
        resolution: &str,
        limit: usize,
    ) -> Result<Vec<Bar>, VenueError>;

    /// [`Self::fetch_bars`] plus those of them that are [odd](OddBar), and those left out for it.
    async fn fetch_bars_and_odd(
        &self,
        instrument: &InstrumentId,
        resolution: &str,
        limit: usize,
    ) -> Result<(Vec<Bar>, Vec<OddBar>), VenueError> {
        let bars = self.fetch_bars(instrument, resolution, limit).await?;
        Ok((bars, Vec::new()))
    }

    /// Every finished bar whose opening time is in `[from_ns, to_ns]`, ascending and
    /// without duplicates, paging as far as the venue needs. An empty result means the
    /// venue has nothing there. The bar still forming is never returned.
    async fn fetch_bars_between(
        &self,
        instrument: &InstrumentId,
        resolution: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<Vec<Bar>, VenueError> {
        let _ = (instrument, resolution, from_ns, to_ns);
        Err(VenueError::Unsupported(format!(
            "historical ranges not supported by {}",
            self.id()
        )))
    }

    /// Whether [`Self::fetch_history_between`] knows the dividends of `instrument`.
    fn has_dividends(&self, instrument: &InstrumentId) -> bool {
        let _ = instrument;
        false
    }

    /// The source that gives a whole series of daily prices when this one fails, if the caller wants one.
    fn backup(&self) -> Option<&Backup> {
        None
    }

    /// [`Self::fetch_bars_between`] plus the dividends whose ex-date is in the range. Their amounts
    /// are in the units of the bars: the same currency, adjusted for the same splits.
    async fn fetch_history_between(
        &self,
        instrument: &InstrumentId,
        resolution: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<(Vec<Bar>, Vec<Dividend>), VenueError> {
        let bars = self
            .fetch_bars_between(instrument, resolution, from_ns, to_ns)
            .await?;
        Ok((bars, Vec::new()))
    }

    /// [`Self::fetch_history_between`] plus a last day without an official close yet, kept apart so
    /// that nobody takes it for a final bar.
    async fn fetch_history(
        &self,
        instrument: &InstrumentId,
        resolution: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<History, VenueError> {
        let (bars, dividends) = self
            .fetch_history_between(instrument, resolution, from_ns, to_ns)
            .await?;
        Ok(History {
            bars,
            dividends,
            ..History::default()
        })
    }

    /// Fetch a Level-2 order book snapshot up to `depth` levels per side.
    async fn fetch_book(
        &self,
        instrument: &InstrumentId,
        depth: usize,
    ) -> Result<OrderBookL2, VenueError> {
        let _ = (instrument, depth);
        Err(VenueError::Unsupported(format!(
            "order book not supported by {}",
            self.id()
        )))
    }
}

/// Authenticated order execution backplane accepting validated [`OrderIntent`] instructions.
#[async_trait]
pub trait ExecutionVenue: Send + Sync {
    /// Venue identifier (e.g. `"alpaca"`, `"ibkr"`, `"zerodha"`).
    fn id(&self) -> &str;

    /// Submit `intent` to the venue and return its execution event.
    async fn submit(&self, intent: &OrderIntent) -> Result<ExecutionEvent, VenueError>;

    /// Cancel an active order identified by `client_order_id`.
    async fn cancel(&self, client_order_id: &str) -> Result<ExecutionEvent, VenueError>;

    /// Fetch currently open positions reported by the venue.
    async fn positions(&self) -> Result<Vec<Position>, VenueError>;

    /// Fetch available account cash balances reported by the venue.
    async fn balances(&self) -> Result<Vec<Money>, VenueError>;
}

/// Common read-only delivery holding representation shared across broker connectors
/// (OpenAlgo, Zerodha, Groww, etc.).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokerHolding {
    /// Exchange trading symbol (e.g. `"INFY"`, `"RELIANCE"`).
    pub symbol: String,
    /// Exchange code (e.g. `"NSE"`, `"BSE"`).
    pub exchange: String,
    /// Optional ISIN identifier when supplied by the broker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isin: Option<String>,
    /// Settled/available demat quantity.
    pub qty: Decimal,
    /// Unsettled T+1 quantity included in the account.
    #[serde(default)]
    pub t1_qty: Decimal,
    /// Pledged/collateral quantity.
    #[serde(default)]
    pub collateral_qty: Decimal,
    /// Average buy price per share when reliably provided by the broker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avg_price: Option<Decimal>,
    /// Last traded price reported by the broker snapshot, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_price: Option<Decimal>,
}

impl BrokerHolding {
    /// Total quantity held (`qty + t1_qty + collateral_qty`).
    #[must_use]
    pub fn total_qty(&self) -> Decimal {
        self.qty + self.t1_qty + self.collateral_qty
    }

    /// Parse this holding's exchange and symbol as a canonical [`InstrumentId`].
    pub fn instrument(&self) -> Result<InstrumentId, VenueError> {
        InstrumentId::try_new(&self.exchange, &self.symbol).map_err(|e| {
            VenueError::Parse(format!(
                "invalid holding instrument '{}:{}': {e}",
                self.exchange, self.symbol
            ))
        })
    }
}

/// Read-only broker portfolio abstraction shared by live display and `holdings sync`.
#[async_trait]
pub trait BrokerPortfolio: Send + Sync {
    /// Canonical lowercase broker identifier (e.g. `"openalgo"`, `"zerodha"`, `"groww"`).
    fn id(&self) -> &str;

    /// Human-readable broker display name (e.g. `"OpenAlgo"`, `"Zerodha"`, `"Groww"`).
    fn name(&self) -> &str;

    /// Fetch current delivery holdings with exact `Decimal` quantities and prices.
    async fn fetch_holdings(&self) -> Result<Vec<BrokerHolding>, VenueError>;
}
