//! Venue traits for market-data feeds and order execution backplanes.

use async_trait::async_trait;
use stockwise_bus::LiveBus;
use stockwise_types::{ExecutionEvent, InstrumentId, OrderIntent};

/// Streaming or polling market-data feed publishing normalized events onto a [`LiveBus`].
#[async_trait]
pub trait MarketFeed: Send + Sync {
    /// Static venue identifier (e.g. `"binance"`, `"alpaca"`, `"paper"`).
    fn venue_id(&self) -> &'static str;

    /// Subscribe to normalized market events for `instruments` and publish them onto `bus`.
    async fn subscribe(&self, instruments: &[InstrumentId], bus: &LiveBus) -> anyhow::Result<()>;
}

/// Order execution backplane accepting validated [`OrderIntent`] instructions.
#[async_trait]
pub trait ExecutionVenue: Send + Sync {
    /// Static venue identifier (e.g. `"paper"`, `"alpaca"`, `"zerodha"`).
    fn venue_id(&self) -> &'static str;

    /// Submit `intent` to the venue and return its synchronous execution acknowledgement or fill.
    async fn submit(&self, intent: &OrderIntent) -> anyhow::Result<ExecutionEvent>;
}
