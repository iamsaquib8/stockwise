//! Deterministic sequenced event bus, clocks, and k-way replay queue for StockWise.

pub mod clock;
pub mod envelope;
pub mod holidays;
pub mod hours;
pub mod live;
pub mod notice;
pub mod replay;

pub use clock::{Clock, SimulatedClock, TzRule, WallClock};
pub use envelope::{BusEvent, EventEnvelope, EventPriority, MonotonicSeq};
pub use live::LiveBus;
pub use notice::{Kind, Notice};
pub use replay::ReplayQueue;

/// Crate identifier used during workspace initialization checks.
pub const CRATE_NAME: &str = env!("CARGO_PKG_NAME");

/// Confirms linkage with [`stockwise_types`].
#[must_use]
pub const fn upstream_types_crate() -> &'static str {
    stockwise_types::CRATE_NAME
}

/// Typed error boundary for `stockwise-bus` clocks, timezone rules, replay queue, and live bus.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BusError {
    /// Attempted to move a [`SimulatedClock`] (or causal replay cursor) backward in time.
    #[error(
        "backward time travel rejected: requested {requested_ns} ns precedes current {current_ns} ns"
    )]
    BackwardTimeTravel {
        /// Current clock timestamp in UTC nanoseconds.
        current_ns: i64,
        /// Requested target timestamp in UTC nanoseconds.
        requested_ns: i64,
    },

    /// Attempted to construct a [`LiveBus`] with an invalid broadcast ring capacity.
    #[error(
        "invalid live bus capacity {0}: must be in 1..={max}",
        max = LiveBus::MAX_CAPACITY
    )]
    InvalidCapacity(usize),

    /// Attempted to publish to a [`LiveBus`] with zero active subscribers.
    #[error("cannot publish event: live bus has no active subscribers")]
    NoSubscribers,

    /// A [`TzRule`] produced a UTC offset outside `chrono::FixedOffset` bounds (`-23:59..=+23:59`).
    #[error("invalid timezone offset: {minutes} minutes is outside -1439..=1439")]
    InvalidTimezoneOffset {
        /// Requested offset east of UTC in minutes.
        minutes: i64,
    },

    /// Monotonic `u64` sequence counter exhausted `u64::MAX`.
    #[error("monotonic sequence counter overflowed u64::MAX")]
    SequenceOverflow,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bus_links_types_and_reexports_crate_root_api() {
        assert_eq!(CRATE_NAME, "stockwise-bus");
        assert_eq!(upstream_types_crate(), "stockwise-types");

        let clock = SimulatedClock::new(100);
        let _wall = WallClock::new();
        let _tz = TzRule::UsEastern;
        let _seq = MonotonicSeq(0);
        let _prio = EventPriority::Risk;
        let _env = EventEnvelope::new(
            MonotonicSeq(0),
            100,
            EventPriority::Risk,
            BusEvent::KillSwitch {
                reason: "root-check".into(),
            },
        );
        let _rq = ReplayQueue::new();
        let _lb = LiveBus::new(8);
        assert_eq!(clock.now_ns(), 100);
    }
}
