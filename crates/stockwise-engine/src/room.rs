//! At most a chosen number of positions at once (`max_positions`), which wraps any [`Strategy`].

use crate::earnings::EarningsBlock;
use crate::error::EngineError;
use crate::reason::{Reason, Reasons};
use crate::rules::Screen;
use crate::short::Direction;
use crate::sim::OpenOrder;
use crate::strategy::{HeldOff, MissedRebalance, Strategy, StrategyContext};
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
    /// Why the strategy wants it, which it only says on its own bar.
    reason: Option<Reason>,
}

/// Wraps a strategy so that it holds at most a number of positions.
///
/// - Orders that open a position wait until all the bars that end together were seen, see
///   [`Strategy::on_bars_end`]. Then the ones with the highest rank get the places that are free, or the
///   first ones in the list of symbols. When one of them gives no order, the next one gets its place.
/// - A place is taken while the position is held or ordered. The account says so, and nothing is remembered
///   here from one bar to the next. A position that is closed frees its place from the next bar on, as its
///   money does.
/// - Orders that close a position pass at once.
pub(crate) struct RoomStrategy {
    inner: Box<dyn Strategy>,
    max: usize,
    direction: Direction,
    /// Ranks the symbols, if the file says how.
    ranks: Option<Screen>,
    /// Where each symbol is in the list.
    places: BTreeMap<InstrumentId, usize>,
    seen: BTreeSet<InstrumentId>,
    /// The bars of the last candidates have ended, so the next event begins new ones.
    ended: bool,
    candidates: Vec<Candidate>,
    /// Positions that the strategy closes on these bars.
    leaving: BTreeSet<InstrumentId>,
    /// Orders sent at the end of these bars that nobody refused.
    chosen: BTreeMap<InstrumentId, String>,
    /// Why the orders at the end of these bars were sent.
    own: Reasons,
    /// Signals on earlier bars that found no free place.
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
            seen: BTreeSet::new(),
            ended: false,
            candidates: Vec::new(),
            leaving: BTreeSet::new(),
            chosen: BTreeMap::new(),
            own: Reasons::new(),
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

    /// Signals that found no place, those of the last bars included.
    fn without_place(&self) -> usize {
        self.left_out + if self.ended { self.candidates.len() } else { 0 }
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
        if self.ended {
            self.left_out = self.without_place();
            self.ended = false;
            self.candidates.clear();
            self.leaving.clear();
            self.chosen.clear();
            self.own.clear();
        }
        if let Some(ranks) = &mut self.ranks {
            ranks.update(&env.payload);
        }
        self.seen.insert(env.payload.instrument().clone());
        let entry = self.direction.entry();
        let mut now = Vec::new();
        let intents = self.inner.on_event(env, ctx);
        let mut why: BTreeMap<_, _> = if intents.is_empty() {
            BTreeMap::new()
        } else {
            self.inner.reasons().into_iter().collect()
        };
        for intent in intents {
            if let OrderIntent::Submit {
                instrument, side, ..
            } = &intent
            {
                if *side != entry {
                    self.leaving.insert(instrument.clone());
                } else if self.direction.held(ctx, instrument).is_zero() {
                    self.candidates.push(Candidate {
                        instrument: instrument.clone(),
                        rank: self.ranks.as_ref().and_then(|r| r.rank(instrument)),
                        reason: why.remove(intent.client_order_id()),
                        intent,
                    });
                    continue;
                }
            }
            now.push(intent);
        }
        now
    }

    fn on_bars_end(
        &mut self,
        now_ns: i64,
        waiting: &[OpenOrder],
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        self.ended = true;
        let mut out = self.inner.on_bars_end(now_ns, waiting, ctx);
        let entry = self.direction.entry();
        let ordered = waiting.iter().filter(|order| order.side == entry);
        let ordered: BTreeSet<_> = ordered.map(|order| order.instrument.clone()).collect();
        // Such an order is on its way already.
        self.candidates.retain(|c| !ordered.contains(&c.instrument));
        let taken = |i: &&InstrumentId| {
            !self.direction.held(ctx, i).is_zero()
                || self.leaving.contains(*i)
                || ordered.contains(*i)
                || self.chosen.contains_key(*i)
        };
        let taken = self.seen.iter().filter(taken).count();
        let mut candidates = std::mem::take(&mut self.candidates);
        candidates.sort_by(|a, b| self.before(a, b));
        let free = self.max.saturating_sub(taken).min(candidates.len());
        self.candidates = candidates.split_off(free);
        for candidate in candidates {
            let id = candidate.intent.client_order_id().to_string();
            let reason = candidate.reason.map(|reason| (id.clone(), reason));
            self.own.extend(reason);
            self.chosen.insert(candidate.instrument, id);
            out.push(candidate.intent);
        }
        out
    }

    fn reasons(&self) -> Reasons {
        let mut all = self.inner.reasons();
        all.extend(self.own.iter().cloned());
        all
    }

    fn on_execution(&mut self, env: &EventEnvelope<ExecutionEvent>, ctx: &StrategyContext<'_>) {
        if let ExecutionEvent::Cancelled { client_order_id }
        | ExecutionEvent::Rejected {
            client_order_id, ..
        } = &env.payload
        {
            self.chosen.retain(|_, id| id != client_order_id);
        }
        self.inner.on_execution(env, ctx);
    }

    fn on_staged(&mut self, id: &str, waits_as: &str) {
        self.inner.on_staged(id, waits_as);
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

    // Which places are taken is known from the account.
    fn save(&self) -> Option<Value> {
        self.inner.save()
    }

    fn restore(&mut self, saved: &Value) -> Result<(), EngineError> {
        self.inner.restore(saved)
    }

    fn missed_rebalance(&self) -> Option<MissedRebalance> {
        self.inner.missed_rebalance()
    }

    fn bars_to_wait(&self, instrument: &InstrumentId) -> Option<usize> {
        self.inner.bars_to_wait(instrument)
    }

    fn held_off(&self, instrument: &InstrumentId) -> Option<HeldOff> {
        self.inner.held_off(instrument)
    }

    fn blocked_reason(&self, instrument: &InstrumentId) -> Option<String> {
        self.inner.blocked_reason(instrument)
    }

    fn earnings_blocks(&self) -> Vec<EarningsBlock> {
        self.inner.earnings_blocks()
    }

    fn warnings(&self) -> Vec<String> {
        self.inner.warnings()
    }

    fn left_out(&self) -> Vec<String> {
        let mut all = self.inner.left_out();
        let n = self.without_place();
        if n > 0 {
            let max = self.max;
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
        self.candidates.clear();
        self.inner.clear_warnings();
    }
}
