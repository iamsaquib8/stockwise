//! Historical backtest / replay k-way min-heap (`ReplayQueue`).

use crate::BusError;
use crate::clock::SimulatedClock;
use crate::envelope::{BusEvent, EventEnvelope, EventPriority, MonotonicSeq};
use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;

#[derive(Debug)]
struct HeapItem(EventEnvelope<BusEvent>);

impl HeapItem {
    fn sort_key(&self) -> (i64, u8, u64) {
        (self.0.ts_ns, self.0.priority.as_u8(), self.0.seq.0)
    }
}

impl PartialEq for HeapItem {
    fn eq(&self, other: &Self) -> bool {
        self.sort_key() == other.sort_key()
    }
}

impl Eq for HeapItem {}

impl PartialOrd for HeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapItem {
    fn cmp(&self, other: &Self) -> Ordering {
        Reverse(self.sort_key()).cmp(&Reverse(other.sort_key()))
    }
}

/// Deterministic min-heap event queue ordering historical events by `(ts_ns, priority, seq)`.
#[derive(Debug, Default)]
pub struct ReplayQueue {
    heap: BinaryHeap<HeapItem>,
    next_seq: u64,
}

impl ReplayQueue {
    /// Construct an empty [`ReplayQueue`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Push a [`BusEvent`] scheduled at `ts_ns` using its natural [`BusEvent::priority`].
    /// Prefer [`Self::try_push`] to handle sequence exhaustion explicitly.
    pub fn push(&mut self, ts_ns: i64, payload: BusEvent) -> MonotonicSeq {
        self.push_with_priority(ts_ns, payload.priority(), payload)
    }

    /// Fallible push using the event's natural [`BusEvent::priority`], returning
    /// [`BusError::SequenceOverflow`] if the monotonic counter is exhausted.
    pub fn try_push(&mut self, ts_ns: i64, payload: BusEvent) -> Result<MonotonicSeq, BusError> {
        self.try_push_with_priority(ts_ns, payload.priority(), payload)
    }

    /// Fallible push with an explicit [`EventPriority`] override.
    pub fn try_push_with_priority(
        &mut self,
        ts_ns: i64,
        priority: EventPriority,
        payload: BusEvent,
    ) -> Result<MonotonicSeq, BusError> {
        let next = self
            .next_seq
            .checked_add(1)
            .ok_or(BusError::SequenceOverflow)?;
        let seq = MonotonicSeq(self.next_seq);
        self.next_seq = next;
        self.heap
            .push(HeapItem(EventEnvelope::new(seq, ts_ns, priority, payload)));
        Ok(seq)
    }

    /// Push a [`BusEvent`] scheduled at `ts_ns` with an explicit [`EventPriority`] override.
    pub fn push_with_priority(
        &mut self,
        ts_ns: i64,
        priority: EventPriority,
        payload: BusEvent,
    ) -> MonotonicSeq {
        let seq = MonotonicSeq(self.next_seq);
        self.next_seq = self.next_seq.saturating_add(1);
        self.heap
            .push(HeapItem(EventEnvelope::new(seq, ts_ns, priority, payload)));
        seq
    }

    /// Pop the next causal [`EventEnvelope`] in `(ts_ns, priority, seq)` order and advance `clock`.
    pub fn pop_next(&mut self, clock: &SimulatedClock) -> Option<EventEnvelope<BusEvent>> {
        let item = self.heap.pop()?;
        let _ = clock.advance_to(item.0.ts_ns);
        Some(item.0)
    }

    /// Pop the next [`EventEnvelope`], returning [`BusError::BackwardTimeTravel`] without dropping
    /// the queued item if its `ts_ns` precedes `clock.now_ns()`.
    pub fn try_pop_next(
        &mut self,
        clock: &SimulatedClock,
    ) -> Result<Option<EventEnvelope<BusEvent>>, BusError> {
        let Some(next) = self.heap.peek() else {
            return Ok(None);
        };
        clock.advance_to(next.0.ts_ns)?;
        Ok(self.heap.pop().map(|item| item.0))
    }

    /// Peek at the next scheduled [`EventEnvelope`] without removing it or advancing a clock.
    #[must_use]
    pub fn peek(&self) -> Option<&EventEnvelope<BusEvent>> {
        self.heap.peek().map(|item| &item.0)
    }

    /// Number of queued events remaining in the heap.
    #[must_use]
    pub fn len(&self) -> usize {
        self.heap.len()
    }

    /// Returns `true` when no events remain in the heap.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.heap.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::Clock;
    use stockwise_types::{
        ExecutionEvent, InstrumentId, MarketEvent, OrderIntent, OrderType, Price, Qty,
        SessionState, Side, Tick, TimeInForce,
    };

    fn sample_tick(ts_ns: i64) -> Tick {
        let id: InstrumentId = "BINANCE:BTCUSDT".parse().unwrap();
        let px = Price::from_mantissa(65_000, 0).unwrap();
        let qty = Qty::from(Price::from_mantissa(1, 0).unwrap().as_decimal());
        Tick {
            instrument: id,
            ts_ns,
            last: px,
            size: qty,
            bid: Some(px),
            ask: Some(px),
            session: SessionState::Regular,
        }
    }

    #[test]
    fn replay_queue_breaks_equal_timestamp_ties_deterministically() {
        let clock = SimulatedClock::new(1_000);
        let mut q = ReplayQueue::new();
        let tick = BusEvent::Market(MarketEvent::Tick(sample_tick(2_000)));
        let exec = BusEvent::Execution(ExecutionEvent::Cancelled {
            client_order_id: "c1".into(),
        });
        let kill = BusEvent::KillSwitch {
            reason: "max daily loss".into(),
        };

        q.push(2_000, tick);
        q.push(2_000, exec);
        q.push(2_000, kill);

        // Same ts_ns = 2_000 -> Risk (KillSwitch) first, Execution second, Market third
        let first = q.pop_next(&clock).unwrap();
        let second = q.pop_next(&clock).unwrap();
        let third = q.pop_next(&clock).unwrap();
        assert!(matches!(first.payload, BusEvent::KillSwitch { .. }));
        assert!(matches!(second.payload, BusEvent::Execution(_)));
        assert!(matches!(third.payload, BusEvent::Market(_)));
        assert_eq!(clock.now_ns(), 2_000);
    }

    #[test]
    fn replay_queue_orders_timestamps_priorities_and_fifo_sequences() {
        let clock = SimulatedClock::new(500);
        let mut q = ReplayQueue::new();
        assert!(q.is_empty());
        assert_eq!(q.len(), 0);

        let id: InstrumentId = "ALPACA:NVDA".parse().unwrap();
        let px = Price::from_mantissa(125, 0).unwrap();
        let qty = Qty::from(Price::from_mantissa(10, 0).unwrap().as_decimal());

        // Out-of-order timestamps + equal-priority FIFO check + Order & Timer priorities
        let s0 = q.push(
            3_000,
            BusEvent::Market(MarketEvent::Tick(sample_tick(3_000))),
        );
        let s1 = q.push_with_priority(
            2_000,
            EventPriority::Timer,
            BusEvent::Market(MarketEvent::Tick(sample_tick(2_000))),
        );
        let s2 = q.push(
            2_000,
            BusEvent::Execution(ExecutionEvent::Cancelled {
                client_order_id: "first-cancel".into(),
            }),
        );
        let s3 = q.push(
            2_000,
            BusEvent::Order(OrderIntent::Submit {
                client_order_id: "ord-1".into(),
                instrument: id,
                side: Side::Buy,
                qty,
                order_type: OrderType::Limit { price: px },
                tif: TimeInForce::Day,
            }),
        );
        let s4 = q.push(
            2_000,
            BusEvent::Execution(ExecutionEvent::Cancelled {
                client_order_id: "second-cancel".into(),
            }),
        );
        let s5 = q.push(
            1_500,
            BusEvent::Market(MarketEvent::Tick(sample_tick(1_500))),
        );

        assert_eq!([s0.0, s1.0, s2.0, s3.0, s4.0, s5.0], [0, 1, 2, 3, 4, 5]);
        assert_eq!(q.len(), 6);
        assert_eq!(q.peek().unwrap().ts_ns, 1_500);

        // 1) ts = 1_500
        let e1 = q.pop_next(&clock).unwrap();
        assert_eq!(e1.ts_ns, 1_500);
        assert_eq!(e1.seq, s5);
        assert_eq!(clock.now_ns(), 1_500);

        // 2) ts = 2_000, Execution (s2 before s4 by FIFO seq)
        let e2 = q.pop_next(&clock).unwrap();
        assert_eq!(
            (e2.ts_ns, e2.priority, e2.seq),
            (2_000, EventPriority::Execution, s2)
        );
        let e3 = q.pop_next(&clock).unwrap();
        assert_eq!(
            (e3.ts_ns, e3.priority, e3.seq),
            (2_000, EventPriority::Execution, s4)
        );

        // 3) ts = 2_000, Order (s3)
        let e4 = q.pop_next(&clock).unwrap();
        assert_eq!(
            (e4.ts_ns, e4.priority, e4.seq),
            (2_000, EventPriority::Order, s3)
        );

        // 4) ts = 2_000, Timer (s1)
        let e5 = q.pop_next(&clock).unwrap();
        assert_eq!(
            (e5.ts_ns, e5.priority, e5.seq),
            (2_000, EventPriority::Timer, s1)
        );
        assert_eq!(clock.now_ns(), 2_000);

        // 5) ts = 3_000, Market (s0)
        let e6 = q.pop_next(&clock).unwrap();
        assert_eq!(
            (e6.ts_ns, e6.priority, e6.seq),
            (3_000, EventPriority::Market, s0)
        );
        assert_eq!(clock.now_ns(), 3_000);

        assert!(q.pop_next(&clock).is_none());
        assert!(q.is_empty());
    }

    #[test]
    fn replay_queue_handles_stale_events_relative_to_clock_safely() {
        let clock = SimulatedClock::new(5_000);
        let mut q = ReplayQueue::new();
        q.push(
            4_000,
            BusEvent::KillSwitch {
                reason: "late historical event".into(),
            },
        );

        // try_pop_next rejects backward timestamp without dropping the item
        assert!(matches!(
            q.try_pop_next(&clock),
            Err(BusError::BackwardTimeTravel {
                current_ns: 5_000,
                requested_ns: 4_000,
            })
        ));
        assert_eq!(q.len(), 1);

        // pop_next drains the item without panicking or moving clock backward
        let env = q.pop_next(&clock).unwrap();
        assert_eq!(env.ts_ns, 4_000);
        assert_eq!(clock.now_ns(), 5_000);
    }
}
