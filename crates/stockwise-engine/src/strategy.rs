//! Unified strategy interface shared by historical replay, paper trading, and live execution.

use stockwise_bus::Clock;
use stockwise_types::{ExecutionEvent, InstrumentId, MarketEvent, OrderIntent};

/// Deterministic trading strategy consuming normalized market and execution events.
pub trait Strategy: Send {
    /// Stable strategy identifier used for telemetry and order tagging.
    fn id(&self) -> &str;

    /// Instruments whose market events this strategy subscribes to.
    fn subscriptions(&self) -> &[InstrumentId];

    /// React to a normalized market event at the current simulation/wall `clock`.
    fn on_market(&mut self, event: &MarketEvent, clock: &dyn Clock) -> Vec<OrderIntent>;

    /// React to an execution event (ack, partial/full fill, cancel, reject) from the backplane.
    fn on_execution(&mut self, event: &ExecutionEvent, clock: &dyn Clock) -> Vec<OrderIntent>;
}
