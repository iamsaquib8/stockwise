//! Venue error types, reconnection policy, and core `MarketFeed` / `ExecutionVenue` traits.

use crate::secrets::SecretError;
use async_trait::async_trait;
use std::time::Duration;
use stockwise_types::{
    Bar, ExecutionEvent, InstrumentId, Money, OrderBookL2, OrderIntent, Position, Price, Tick,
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

    /// Venue answered HTTP 404: the symbol, order or endpoint does not exist.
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

    /// Fetch up to `limit` historical OHLCV bars at `resolution` (`1m`, `5m`, `15m`, `1h`, `1d`).
    async fn fetch_bars(
        &self,
        instrument: &InstrumentId,
        resolution: &str,
        limit: usize,
    ) -> Result<Vec<Bar>, VenueError>;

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
