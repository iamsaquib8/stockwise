//! Live async broadcast event bus (`LiveBus`) backed by `tokio::sync::broadcast`.

use crate::BusError;
use crate::clock::{Clock, WallClock};
use crate::envelope::{BusEvent, EventEnvelope, MonotonicSeq};
use std::fmt;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;

/// Multi-producer, multi-consumer live broadcast bus stamping monotonic sequence numbers and timestamps.
#[derive(Clone)]
pub struct LiveBus {
    tx: broadcast::Sender<EventEnvelope<BusEvent>>,
    capacity: usize,
    /// Guards `(receiver_count check, seq allocation, clock read, tx.send)` so concurrent
    /// producers cannot interleave sequence numbers or timestamps on the broadcast ring.
    next_seq: Arc<Mutex<u64>>,
    clock: Arc<dyn Clock>,
}

impl fmt::Debug for LiveBus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let next_seq = *self.next_seq.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("LiveBus")
            .field("capacity", &self.capacity)
            .field("subscriber_count", &self.tx.receiver_count())
            .field("next_seq", &next_seq)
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
            next_seq: Arc::new(Mutex::new(0)),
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
            next_seq: Arc::new(Mutex::new(0)),
            clock,
        })
    }

    /// Publish `payload` to all active subscribers, returning its assigned [`MonotonicSeq`]
    /// or [`BusError::NoSubscribers`] when zero receivers are subscribed.
    ///
    /// Serializes subscriber checking, sequence assignment, clock sampling, and non-blocking
    /// broadcast submission so every subscriber observes strictly increasing `seq` values and
    /// non-decreasing `ts_ns` values under concurrent producers (for monotonic clocks).
    pub fn publish(&self, payload: BusEvent) -> Result<MonotonicSeq, BusError> {
        let mut next_seq = self.next_seq.lock().unwrap_or_else(|e| e.into_inner());
        if self.tx.receiver_count() == 0 {
            return Err(BusError::NoSubscribers);
        }
        let seq_num = *next_seq;
        let updated = seq_num.checked_add(1).ok_or(BusError::SequenceOverflow)?;
        let seq = MonotonicSeq(seq_num);
        let ts_ns = self.clock.now_ns();
        let priority = payload.priority();
        let envelope = EventEnvelope::new(seq, ts_ns, priority, payload);
        self.tx
            .send(envelope)
            .map_err(|_| BusError::NoSubscribers)?;
        *next_seq = updated;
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

    #[tokio::test]
    async fn live_bus_serializes_concurrent_producers_without_gaps_or_inversions() {
        use std::sync::atomic::{AtomicI64, Ordering};
        use std::thread;

        struct TickingClock(AtomicI64);
        impl Clock for TickingClock {
            fn now_ns(&self) -> i64 {
                self.0.fetch_add(1, Ordering::Relaxed)
            }
        }

        const PRODUCERS: usize = 8;
        const PER_PRODUCER: usize = 64;
        const TOTAL: usize = PRODUCERS * PER_PRODUCER;

        let clock = Arc::new(TickingClock(AtomicI64::new(1_000)));
        let bus = LiveBus::try_with_clock(TOTAL * 2, clock).unwrap();
        let mut rx_a = bus.subscribe();
        let mut rx_b = bus.subscribe();

        let barrier = Arc::new(std::sync::Barrier::new(PRODUCERS));
        let mut handles = Vec::with_capacity(PRODUCERS);
        for p in 0..PRODUCERS {
            let b = bus.clone();
            let bar = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                bar.wait();
                for i in 0..PER_PRODUCER {
                    let seq = b
                        .publish(BusEvent::Execution(ExecutionEvent::Cancelled {
                            client_order_id: format!("p{p}-i{i}"),
                        }))
                        .unwrap();
                    assert!(seq.0 < TOTAL as u64);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        for rx in [&mut rx_a, &mut rx_b] {
            let mut prev_ts = i64::MIN;
            for expected in 0..TOTAL {
                let env = rx.recv().await.unwrap();
                assert_eq!(
                    env.seq,
                    MonotonicSeq(expected as u64),
                    "sequence gap or inversion observed"
                );
                assert!(
                    env.ts_ns >= prev_ts,
                    "timestamp regressed: {} < {}",
                    env.ts_ns,
                    prev_ts
                );
                prev_ts = env.ts_ns;
            }
        }

        // Failed publish with zero subscribers does not consume a sequence number.
        drop(rx_a);
        drop(rx_b);
        assert_eq!(
            bus.publish(BusEvent::KillSwitch {
                reason: "dropped".into(),
            }),
            Err(BusError::NoSubscribers)
        );
        let mut rx_c = bus.subscribe();
        let next = bus
            .publish(BusEvent::KillSwitch {
                reason: "resumed".into(),
            })
            .unwrap();
        assert_eq!(next, MonotonicSeq(TOTAL as u64));
        assert_eq!(rx_c.recv().await.unwrap().seq, MonotonicSeq(TOTAL as u64));
    }
}
