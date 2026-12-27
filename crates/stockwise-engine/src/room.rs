//! At most a chosen number of positions at once (`max_positions`), which wraps any [`Strategy`].

use crate::error::EngineError;
use crate::rules::Screen;
use crate::short::Direction;
use crate::strategy::{MissedRebalance, Strategy, StrategyContext, saved_state};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use stockwise_bus::EventEnvelope;
use stockwise_types::{Bar, ExecutionEvent, InstrumentId, MarketEvent, OrderIntent};

/// A signal to open a position that waits for the end of its bars.
struct Candidate {
    instrument: InstrumentId,
    intent: OrderIntent,
    rank: Option<f64>,
}

/// What [`RoomStrategy`] cannot work out again.
#[derive(Serialize, Deserialize)]
struct Saved {
    ordered: BTreeMap<InstrumentId, String>,
    inner: Option<Value>,
}

/// Wraps a strategy so that it holds at most a number of positions.
///
/// - Orders that open a position wait until all the bars that end together were seen, see
///   [`Strategy::on_bars_end`]. Then the ones with the highest rank get the places that are free, or the
///   first ones in the list of symbols.
/// - A place is taken while the position is held or ordered. One that is closed frees its place from the
///   next bar on, as its money does.
/// - Orders that close a position pass at once.
pub(crate) struct RoomStrategy {
    inner: Box<dyn Strategy>,
    max: usize,
    direction: Direction,
    /// Ranks the symbols, if the file says how.
    ranks: Option<Screen>,
    /// Where each symbol is in the list.
    places: BTreeMap<InstrumentId, usize>,
    /// The end of the newest bars.
    ended_ns: i64,
    candidates: Vec<Candidate>,
    /// Positions that the strategy closes on the newest bars.
    leaving: BTreeSet<InstrumentId>,
    /// Orders that were sent to open a position and have no answer yet.
    ordered: BTreeMap<InstrumentId, String>,
    seen: BTreeSet<InstrumentId>,
    /// Signals that found no free place.
    left_out: usize,
}

impl RoomStrategy {
    pub(crate) fn new(
        inner: Box<dyn Strategy>,
        max: usize,
        direction: Direction,
        ranks: Option<Screen>,
        symbols: &[InstrumentId],
    ) -> Self {
        Self {
            inner,
            max,
            direction,
            ranks,
            places: symbols.iter().cloned().zip(0..).collect(),
            ended_ns: i64::MIN,
            candidates: Vec::new(),
            leaving: BTreeSet::new(),
            ordered: BTreeMap::new(),
            seen: BTreeSet::new(),
            left_out: 0,
        }
    }

    fn before(&self, a: &Candidate, b: &Candidate) -> Ordering {
        // A symbol whose rank is not known yet comes after all others.
        let ranks = match (a.rank, b.rank) {
            (Some(a), Some(b)) => b.total_cmp(&a),
            (a, b) => b.is_some().cmp(&a.is_some()),
        };
        let place = |c: &Candidate| self.places.get(&c.instrument).copied();
        let places = place(a)
            .unwrap_or(usize::MAX)
            .cmp(&place(b).unwrap_or(usize::MAX));
        ranks
            .then(places)
            .then_with(|| a.instrument.cmp(&b.instrument))
    }
}

impl Strategy for RoomStrategy {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn on_event(
        &mut self,
        env: &EventEnvelope<MarketEvent>,
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        let instrument = env.payload.instrument();
        if env.payload.ts_ns() > self.ended_ns {
            self.ended_ns = env.payload.ts_ns();
            // Those of bars that nobody ended, as before the first day of a test.
            self.candidates.clear();
            self.leaving.clear();
        }
        if let Some(ranks) = &mut self.ranks {
            ranks.update(&env.payload);
        }
        self.seen.insert(instrument.clone());
        let entry = self.direction.entry();
        let mut now = Vec::new();
        for intent in self.inner.on_event(env, ctx) {
            let OrderIntent::Submit {
                instrument, side, ..
            } = &intent
            else {
                now.push(intent);
                continue;
            };
            let holds = !self.direction.held(ctx, instrument).is_zero();
            if *side == entry && !holds {
                self.candidates.push(Candidate {
                    instrument: instrument.clone(),
                    rank: self.ranks.as_ref().and_then(|r| r.rank(instrument)),
                    intent,
                });
            } else {
                if *side != entry {
                    self.leaving.insert(instrument.clone());
                }
                now.push(intent);
            }
        }
        now
    }

    fn on_bars_end(&mut self, now_ns: i64, ctx: &StrategyContext<'_>) -> Vec<OrderIntent> {
        let mut out = self.inner.on_bars_end(now_ns, ctx);
        let holds = |i: &&InstrumentId| !self.direction.held(ctx, i).is_zero();
        let held: BTreeSet<_> = self.seen.iter().filter(holds).cloned().collect();
        // It is known from the account now.
        self.ordered
            .retain(|instrument, _| !held.contains(instrument));
        let mut taken = held;
        taken.extend(self.leaving.iter().cloned());
        taken.extend(self.ordered.keys().cloned());
        let mut candidates = std::mem::take(&mut self.candidates);
        candidates.sort_by(|a, b| self.before(a, b));
        for Candidate {
            instrument, intent, ..
        } in candidates
        {
            // An order that waits has its place already.
            if !self.ordered.contains_key(&instrument) {
                if taken.len() >= self.max {
                    self.left_out += 1;
                    continue;
                }
                taken.insert(instrument.clone());
                let id = intent.client_order_id().to_string();
                self.ordered.insert(instrument, id);
            }
            out.push(intent);
        }
        out
    }

    fn on_execution(&mut self, env: &EventEnvelope<ExecutionEvent>, ctx: &StrategyContext<'_>) {
        if let ExecutionEvent::Cancelled { client_order_id }
        | ExecutionEvent::Rejected {
            client_order_id, ..
        } = &env.payload
        {
            self.ordered.retain(|_, id| id != client_order_id);
        }
        self.inner.on_execution(env, ctx);
    }

    fn on_reference(&mut self, bar: &Bar) {
        if let Some(ranks) = &mut self.ranks {
            ranks.on_reference(bar);
        }
        self.inner.on_reference(bar);
    }

    fn set_order_prefix(&mut self, prefix: &str) {
        self.inner.set_order_prefix(prefix);
    }

    fn save(&self) -> Option<Value> {
        let saved = Saved {
            ordered: self.ordered.clone(),
            inner: self.inner.save(),
        };
        serde_json::to_value(saved).ok()
    }

    fn restore(&mut self, saved: &Value) -> Result<(), EngineError> {
        let saved: Saved = saved_state(saved)?;
        self.ordered = saved.ordered;
        saved
            .inner
            .map_or(Ok(()), |inner| self.inner.restore(&inner))
    }

    fn missed_rebalance(&self) -> Option<MissedRebalance> {
        self.inner.missed_rebalance()
    }

    fn bars_to_wait(&self, instrument: &InstrumentId) -> Option<usize> {
        self.inner.bars_to_wait(instrument)
    }

    fn warnings(&self) -> Vec<String> {
        self.inner.warnings()
    }

    fn left_out(&self) -> Vec<String> {
        let mut all = self.inner.left_out();
        if self.left_out > 0 {
            let (max, n) = (self.max, self.left_out);
            let signals = if n == 1 { "signal" } else { "signals" };
            let chosen = if self.ranks.is_some() {
                "the highest `rank_by` came first"
            } else {
                "without `rank_by` the first symbols of the list came first"
            };
            all.push(format!(
                "max_positions = {max} left no room for {n} {signals}: {chosen}"
            ));
        }
        all
    }

    fn clear_warnings(&mut self) {
        self.left_out = 0;
        self.inner.clear_warnings();
    }
}
