//! Monotonically sequenced envelopes (`MonotonicSeq`, `EventPriority`, `EventEnvelope`) and `BusEvent`.

use serde::{Deserialize, Serialize};
use std::fmt;
use stockwise_types::{ExecutionEvent, MarketEvent, OrderIntent, RiskLimits};

/// Strictly increasing per-bus sequence identifier used for causal ordering and FIFO tie-breaking.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct MonotonicSeq(pub u64);

impl MonotonicSeq {
    /// Initial sequence number (`0`).
    pub const ZERO: Self = Self(0);

    /// Wrap a raw `u64` sequence value.
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Return the underlying `u64` value.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for MonotonicSeq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl From<u64> for MonotonicSeq {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

impl From<MonotonicSeq> for u64 {
    fn from(seq: MonotonicSeq) -> Self {
        seq.0
    }
}

/// Deterministic event priority tier used to break equal-timestamp ties (`0` = highest priority).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum EventPriority {
    /// Emergency risk controls and kill-switch trips (`0`, processed first on timestamp tie).
    Risk = 0,
    /// Venue execution reports and fills (`1`).
    Execution = 1,
    /// Outbound order lifecycle intents (`2`).
    Order = 2,
    /// Streaming market data ticks, bars, and order book snapshots (`3`).
    Market = 3,
    /// Scheduled timers and periodic housekeeping callbacks (`4`, processed last on timestamp tie).
    Timer = 4,
}

impl EventPriority {
    /// Return the numeric priority rank (`0..=4`, lower = higher priority).
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

/// Sequenced, timestamped, and prioritized message wrapper carried across replay and live buses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventEnvelope<T> {
    /// Monotonically increasing bus sequence number.
    pub seq: MonotonicSeq,
    /// Event timestamp in UTC nanoseconds since the Unix epoch.
    pub ts_ns: i64,
    /// Deterministic tie-break priority class.
    pub priority: EventPriority,
    /// Wrapped domain event payload.
    pub payload: T,
}

impl<T> EventEnvelope<T> {
    /// Construct a new [`EventEnvelope`].
    #[must_use]
    pub const fn new(seq: MonotonicSeq, ts_ns: i64, priority: EventPriority, payload: T) -> Self {
        Self {
            seq,
            ts_ns,
            priority,
            payload,
        }
    }
}

/// Top-level domain event multiplexed across [`crate::ReplayQueue`] and [`crate::LiveBus`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BusEvent {
    /// Inbound streaming market data update.
    Market(MarketEvent),
    /// Outbound strategy/engine order intent.
    Order(OrderIntent),
    /// Inbound venue execution acknowledgement, fill, cancellation, or rejection.
    Execution(ExecutionEvent),
    /// Emergency risk kill-switch activation halting new risk.
    KillSwitch {
        /// Human-readable reason for tripping the kill switch.
        reason: String,
    },
    /// Something without an event of its own changed, so whoever shows it reads it again.
    Changed {
        /// Name of what changed, agreed between publisher and reader.
        what: String,
    },
}

impl BusEvent {
    /// Deterministic [`EventPriority`] class assigned to this [`BusEvent`].
    #[must_use]
    pub const fn priority(&self) -> EventPriority {
        match self {
            Self::KillSwitch { .. } => EventPriority::Risk,
            Self::Execution(_) => EventPriority::Execution,
            Self::Order(_) => EventPriority::Order,
            Self::Market(_) => EventPriority::Market,
            Self::Changed { .. } => EventPriority::Timer,
        }
    }

    /// Emit [`BusEvent::KillSwitch`] when `limits.kill_switch_armed` is `true`.
    #[must_use]
    pub fn kill_switch_if_armed(limits: &RiskLimits, reason: impl Into<String>) -> Option<Self> {
        limits.kill_switch_armed.then(|| Self::KillSwitch {
            reason: reason.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stockwise_types::{InstrumentId, OrderType, Price, Qty, Side, TimeInForce};

    #[test]
    fn bus_event_assigns_deterministic_priority_tiers_and_checks_risk_limits() {
        let id: InstrumentId = "BINANCE:BTCUSDT".parse().unwrap();
        let px = Price::from_mantissa(64_000, 0).unwrap();
        let qty = Qty::from(Price::from_mantissa(1, 0).unwrap().as_decimal());

        let kill = BusEvent::KillSwitch {
            reason: "max daily loss".into(),
        };
        let exec = BusEvent::Execution(ExecutionEvent::Cancelled {
            client_order_id: "c1".into(),
        });
        let order = BusEvent::Order(OrderIntent::Submit {
            client_order_id: "o1".into(),
            instrument: id.clone(),
            side: Side::Buy,
            qty,
            order_type: OrderType::Limit { price: px },
            tif: TimeInForce::Gtc,
        });
        let market = BusEvent::Market(MarketEvent::Tick(stockwise_types::Tick {
            instrument: id,
            ts_ns: 1_000,
            last: px,
            size: qty,
            bid: Some(px),
            ask: Some(px),
            session: stockwise_types::SessionState::Regular,
        }));

        assert_eq!(kill.priority(), EventPriority::Risk);
        assert_eq!(exec.priority(), EventPriority::Execution);
        assert_eq!(order.priority(), EventPriority::Order);
        assert_eq!(market.priority(), EventPriority::Market);
        assert!(EventPriority::Risk < EventPriority::Execution);
        assert!(EventPriority::Execution < EventPriority::Order);
        assert!(EventPriority::Order < EventPriority::Market);
        assert!(EventPriority::Market < EventPriority::Timer);

        let one = Price::from_mantissa(1, 0).unwrap().as_decimal();
        let disarmed = RiskLimits {
            max_order_notional: one,
            max_position_weight_pct: one,
            max_daily_loss: one,
            kill_switch_armed: false,
        };
        assert!(BusEvent::kill_switch_if_armed(&disarmed, "armed").is_none());

        let armed = RiskLimits {
            kill_switch_armed: true,
            ..disarmed
        };
        assert_eq!(
            BusEvent::kill_switch_if_armed(&armed, "manual halt"),
            Some(BusEvent::KillSwitch {
                reason: "manual halt".into(),
            })
        );
    }
}
