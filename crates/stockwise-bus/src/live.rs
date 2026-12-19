//! Live async broadcast event bus (`LiveBus`) backed by `tokio::sync::broadcast`.

use crate::BusError;
use crate::clock::{Clock, WallClock};
use crate::envelope::{BusEvent, EventEnvelope, MonotonicSeq};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::broadcast;

/// Multi-producer, multi-consumer live broadcast bus stamping monotonic sequence numbers and timestamps.
#[derive(Clone)]
pub struct LiveBus {
    tx: broadcast::Sender<EventEnvelope<BusEvent>>,
    capacity: usize,
    next_seq: Arc<AtomicU64>,
    clock: Arc<dyn Clock>,
}

impl fmt::Debug for LiveBus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LiveBus")
            .field("capacity", &self.capacity)
            .field("subscriber_count", &self.tx.receiver_count())
            .field("next_seq", &self.next_seq.load(Ordering::Relaxed))
            .finish()
    }
}

impl LiveBus {
    /// Maximum supported `tokio::sync::broadcast` ring capacity.
    pub const MAX_CAPACITY: usize = usize::MAX >> 1;

    /// Create a [`LiveBus`] with `capacity` buffered slots, clamping out-of-range capacities
    /// (`0` becomes `1`) so construction never panics. Use [`LiveBus::try_new`] to reject `0`.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self::with_clock(capacity, Arc::new(WallClock::new()))
    }

    /// Create a [`LiveBus`] with a custom [`Clock`], clamping out-of-range capacities.
    #[must_use]
    pub fn with_clock(capacity: usize, clock: Arc<dyn Clock>) -> Self {
        let clamped = capacity.clamp(1, Self::MAX_CAPACITY);
        let (tx, _) = broadcast::channel(clamped);
        Self {
            tx,
            capacity: clamped,
            next_seq: Arc::new(AtomicU64::new(0)),
            clock,
        }
    }

    /// Create a validated [`LiveBus`], returning [`BusError::InvalidCapacity`] if `capacity == 0`
    /// or `capacity > LiveBus::MAX_CAPACITY`.
    pub fn try_new(capacity: usize) -> Result<Self, BusError> {
        Self::try_with_clock(capacity, Arc::new(WallClock::new()))
    }

    /// Create a validated [`LiveBus`] with a custom [`Clock`].
    pub fn try_with_clock(capacity: usize, clock: Arc<dyn Clock>) -> Result<Self, BusError> {
        if capacity == 0 || capacity > Self::MAX_CAPACITY {
            return Err(BusError::InvalidCapacity(capacity));
        }
        let (tx, _) = broadcast::channel(capacity);
        Ok(Self {
            tx,
            capacity,
            next_seq: Arc::new(AtomicU64::new(0)),
            clock,
        })
    }

    /// Publish `payload` to all active subscribers, returning its assigned [`MonotonicSeq`]
    /// or [`BusError::NoSubscribers`] when zero receivers are subscribed.
    pub fn publish(&self, payload: BusEvent) -> Result<MonotonicSeq, BusError> {
        if self.tx.receiver_count() == 0 {
            return Err(BusError::NoSubscribers);
        }
        let seq_num = self
            .next_seq
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                cur.checked_add(1)
            })
            .map_err(|_| BusError::SequenceOverflow)?;
        let seq = MonotonicSeq(seq_num);
        let ts_ns = self.clock.now_ns();
        let priority = payload.priority();
        let envelope = EventEnvelope::new(seq, ts_ns, priority, payload);
        self.tx
            .send(envelope)
            .map_err(|_| BusError::NoSubscribers)?;
        Ok(seq)
    }

    /// Subscribe a new [`broadcast::Receiver`] to future events published on this bus.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<EventEnvelope<BusEvent>> {
        self.tx.subscribe()
    }

    /// Current number of active [`broadcast::Receiver`] subscriptions.
    #[must_use]
    pub fn subscriber_count(&self) -> usize {
        self.tx.receiver_count()
    }

    /// Configured ring-buffer capacity of this bus.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::SimulatedClock;
    use crate::envelope::EventPriority;
    use stockwise_types::{
        ExecutionEvent, InstrumentId, MarketEvent, Price, Qty, SessionState, Tick,
    };

    fn sample_market_event(ts_ns: i64) -> BusEvent {
        let id: InstrumentId = "BINANCE:ETHUSDT".parse().unwrap();
        let px = Price::from_mantissa(3_200, 0).unwrap();
        let qty = Qty::from(Price::from_mantissa(2, 0).unwrap().as_decimal());
        BusEvent::Market(MarketEvent::Tick(Tick {
            instrument: id,
            ts_ns,
            last: px,
            size: qty,
            bid: Some(px),
            ask: Some(px),
            session: SessionState::Regular,
        }))
    }

    #[test]
    fn live_bus_validates_capacity_and_zero_subscribers() {
        assert_eq!(
            LiveBus::try_new(0).unwrap_err(),
            BusError::InvalidCapacity(0)
        );

        // LiveBus::new(0) clamps safely to 1 instead of panicking
        let clamped = LiveBus::new(0);
        assert_eq!(clamped.capacity(), 1);
        assert_eq!(clamped.subscriber_count(), 0);

        // Publishing with 0 active subscribers returns BusError::NoSubscribers
        assert_eq!(
            clamped.publish(BusEvent::KillSwitch {
                reason: "test".into(),
            }),
            Err(BusError::NoSubscribers)
        );
    }

    #[tokio::test]
    async fn live_bus_fans_out_sequenced_envelopes_to_multiple_async_subscribers() {
        let clock = Arc::new(SimulatedClock::new(10_000));
        let bus = LiveBus::try_with_clock(16, Arc::clone(&clock) as Arc<dyn Clock>).unwrap();
        assert_eq!(bus.capacity(), 16);

        let mut rx_a = bus.subscribe();
        let mut rx_b = bus.subscribe();
        assert_eq!(bus.subscriber_count(), 2);

        let seq0 = bus.publish(sample_market_event(10_000)).unwrap();
        clock.advance_to(20_000).unwrap();
        let seq1 = bus
            .publish(BusEvent::Execution(ExecutionEvent::Cancelled {
                client_order_id: "ord-42".into(),
            }))
            .unwrap();
        clock.advance_to(30_000).unwrap();
        let seq2 = bus
            .publish(BusEvent::KillSwitch {
                reason: "drawdown breach".into(),
            })
            .unwrap();

        assert_eq!([seq0.0, seq1.0, seq2.0], [0, 1, 2]);

        for rx in [&mut rx_a, &mut rx_b] {
            let e0 = rx.recv().await.unwrap();
            assert_eq!(e0.seq, MonotonicSeq(0));
            assert_eq!(e0.ts_ns, 10_000);
            assert_eq!(e0.priority, EventPriority::Market);
            assert!(matches!(e0.payload, BusEvent::Market(_)));

            let e1 = rx.recv().await.unwrap();
            assert_eq!(e1.seq, MonotonicSeq(1));
            assert_eq!(e1.ts_ns, 20_000);
            assert_eq!(e1.priority, EventPriority::Execution);
            assert!(matches!(e1.payload, BusEvent::Execution(_)));

            let e2 = rx.recv().await.unwrap();
            assert_eq!(e2.seq, MonotonicSeq(2));
            assert_eq!(e2.ts_ns, 30_000);
            assert_eq!(e2.priority, EventPriority::Risk);
            assert!(matches!(e2.payload, BusEvent::KillSwitch { .. }));
        }

        // Dropping all subscribers transitions subsequent publish back to NoSubscribers
        drop(rx_a);
        drop(rx_b);
        assert_eq!(bus.subscriber_count(), 0);
        assert_eq!(
            bus.publish(sample_market_event(40_000)),
            Err(BusError::NoSubscribers)
        );
    }
}
