//! Stops, a target, an exit after a number of bars and a pause after a sale, which wrap any [`Strategy`],
//! so every run mode shares one implementation.

use crate::earnings::EarningsBlock;
use crate::error::EngineError;
use crate::indicators::AtrState;
use crate::reason::{Reason, ReasonKind, Reasons};
use crate::short::Direction;
use crate::sim::OpenOrder;
use crate::strategies::event_high_low_close;
use crate::strategy::{HeldOff, MissedRebalance, Strategy, StrategyContext};
use rust_decimal::Decimal;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use serde_json::Value;
use std::collections::BTreeMap;
use stockwise_bus::EventEnvelope;
use stockwise_types::{
    Bar, ExecutionEvent, InstrumentId, MarketEvent, OrderIntent, OrderType, Qty, TimeInForce,
};

/// ATR stop distance as `(multiple, period)`.
pub type AtrStop = (f64, usize);

/// The best close since entry, and the stop price it has earned so far.
#[derive(Debug, Clone, Copy)]
struct Trail {
    /// The highest close of a long position, the lowest of a short one.
    best: Decimal,
    stop: Option<Decimal>,
    /// Which of the two set the stop.
    by: ReasonKind,
}

#[derive(Debug, Clone, Default)]
struct ExitState {
    atr: Option<AtrState>,
    trail: Option<Trail>,
    /// Bars of the instrument that ended while the position was held.
    held_bars: usize,
    /// Bars of the instrument that ended since the strategy last sold, if it did.
    since_exit: Option<usize>,
    /// A buy was left out since then.
    left_out: bool,
}

/// Wraps a strategy and sells the whole long position when a close falls below its trailing stop, at a loss
/// or gain counted from the price paid ([`Self::with_stop_loss`], [`Self::with_take_profit`]), or after a
/// number of bars ([`Self::with_exit_after`]).
///
/// - The stop is the highest close since entry, minus a percentage and/or a multiple of ATR. With
///   both, the higher (tighter) stop wins. It only ever moves up, even when ATR grows.
/// - It decides on the event just seen and sends a market order, like the built-in strategies. The
///   entry event sets the first stop, so the earliest exit is the next event.
/// - ATR and closes are measured per event: a tick counts as a bar with `high = low = close`. Until
///   ATR has seen `atr_period` events, the ATR stop is inactive.
/// - When the stop fires, the inner strategy's new orders for that instrument in that event are
///   dropped, so there is one exit and no instant re-buy. From the next event on it may buy again, or
///   later with [`Self::with_wait_after_exit`], and the new position gets a fresh stop.
/// - Short positions are left untouched, unless [`Self::with_direction`] says that the strategy sells short.
///   Then all of this is turned around: the stop is above the lowest close, only ever moves down, and buys
///   back when a close is above it. Long positions are then left untouched.
pub struct TrailingStopStrategy {
    inner: Box<dyn Strategy>,
    trailing_pct: Option<Decimal>,
    atr: Option<AtrStop>,
    stop_loss_pct: Option<Decimal>,
    take_profit_pct: Option<Decimal>,
    exit_after: Option<usize>,
    wait_after: Option<usize>,
    direction: Direction,
    seq: u64,
    /// Why its own orders of the last event were sent.
    own: Reasons,
    states: BTreeMap<InstrumentId, ExitState>,
    /// After how many sales a buy was left out.
    left_out: usize,
}

impl TrailingStopStrategy {
    /// Wrap `inner` with a stop `trailing_pct` percent and/or `atr` below
    /// the highest close since entry.
    #[must_use]
    pub fn new(
        inner: Box<dyn Strategy>,
        trailing_pct: Option<Decimal>,
        atr: Option<AtrStop>,
    ) -> Self {
        Self {
            inner,
            trailing_pct,
            atr,
            stop_loss_pct: None,
            take_profit_pct: None,
            exit_after: None,
            wait_after: None,
            direction: Direction::Long,
            seq: 0,
            own: Reasons::new(),
            states: BTreeMap::new(),
            left_out: 0,
        }
    }

    /// Also sell when a close is `pct` percent or more below the average price paid, without charges.
    #[must_use]
    pub const fn with_stop_loss(mut self, pct: Decimal) -> Self {
        self.stop_loss_pct = Some(pct);
        self
    }

    /// Also sell when a close is `pct` percent or more above the average price paid, without charges. It
    /// is no limit order: the sale fills at the next price, which can be better or worse.
    #[must_use]
    pub const fn with_take_profit(mut self, pct: Decimal) -> Self {
        self.take_profit_pct = Some(pct);
        self
    }

    /// Open no new position for the signals of the first `bars` events of the instrument that end after
    /// the strategy closed one, whatever closed it. The bar at whose open the exit filled is the first.
    /// Orders that close a position always pass.
    #[must_use]
    pub const fn with_wait_after_exit(mut self, bars: usize) -> Self {
        self.wait_after = Some(bars);
        self
    }

    /// Also sell after `bars` events of the instrument that ended while it was held, whatever the
    /// price. The bar at whose open the entry filled is the first one. An exit that did not fill is
    /// asked for again on each later event.
    #[must_use]
    pub fn with_exit_after(mut self, bars: usize) -> Self {
        self.exit_after = Some(bars);
        self
    }

    /// Watch the positions of a strategy that trades this way, and no others.
    #[must_use]
    pub const fn with_direction(mut self, direction: Direction) -> Self {
        self.direction = direction;
        self
    }

    /// Move `inst`'s trail along for `close`, starting it if needed, and return the current stop.
    fn advance(&mut self, inst: &InstrumentId, close: Decimal) -> Option<Decimal> {
        let direction = self.direction;
        // Of two prices the one that is better for the position, which is also the tighter stop.
        let better = |a: Decimal, b: Decimal| match direction {
            Direction::Long => a.max(b),
            Direction::Short => a.min(b),
        };
        let state = self.states.entry(inst.clone()).or_default();
        let best = state.trail.map_or(close, |t| better(t.best, close));
        let away = |distance: Decimal| match direction {
            Direction::Long => best.checked_sub(distance),
            Direction::Short => best.checked_add(distance),
        };
        let pct_stop = self
            .trailing_pct
            .and_then(|pct| away(best * (pct / Decimal::ONE_HUNDRED)));
        let atr_stop = self
            .atr
            .and_then(|(mult, _)| away(Decimal::from_f64(mult * state.atr.as_ref()?.value()?)?));
        let earned = state.trail.and_then(|t| Some((t.stop?, t.by)));
        let new = [
            (pct_stop, ReasonKind::TrailingStop),
            (atr_stop, ReasonKind::AtrStop),
        ];
        let new = new.into_iter().filter_map(|(stop, by)| Some((stop?, by)));
        let tightest = earned.into_iter().chain(new).reduce(|a, b| {
            // The one that was there first stays when both are the same.
            if better(a.0, b.0) == a.0 { a } else { b }
        });
        let stop = tightest.map(|(stop, _)| stop);
        let by = tightest.map_or(ReasonKind::TrailingStop, |(_, by)| by);
        state.trail = Some(Trail { best, stop, by });
        stop
    }

    fn held(&self, ctx: &StrategyContext<'_>, inst: &InstrumentId) -> Option<Decimal> {
        Some(self.direction.held(ctx, inst)).filter(|held| *held > Decimal::ZERO)
    }

    /// Whether `close` is as far from the average price of the position as a loss or a gain may be, and which of
    /// the two it is.
    fn far_from_entry(
        &self,
        ctx: &StrategyContext<'_>,
        inst: &InstrumentId,
        close: Decimal,
    ) -> Option<ReasonKind> {
        // The account knows the price, also after a restart, and in the shares that trade now.
        let paid = ctx.ledger.position(inst)?.avg_unit_cost()?;
        let away = |pct: Decimal| paid.checked_mul(pct / Decimal::ONE_HUNDRED);
        let gain = match self.direction {
            Direction::Long => close - paid,
            Direction::Short => paid - close,
        };
        let lost = self
            .stop_loss_pct
            .and_then(away)
            .is_some_and(|d| -gain >= d);
        let won = self
            .take_profit_pct
            .and_then(away)
            .is_some_and(|d| gain >= d);
        if lost {
            Some(ReasonKind::StopLoss)
        } else {
            won.then_some(ReasonKind::TakeProfit)
        }
    }

    /// Why a position is closed, in words.
    fn reason(&self, kind: ReasonKind) -> Reason {
        let pct = |pct: Option<Decimal>| pct.unwrap_or_default().normalize();
        let text = match kind {
            ReasonKind::StopLoss => format!("stop loss {}%", pct(self.stop_loss_pct)),
            ReasonKind::TakeProfit => format!("take profit {}%", pct(self.take_profit_pct)),
            ReasonKind::AtrStop => {
                let (multiple, period) = self.atr.unwrap_or_default();
                format!("stop at {multiple} ATR({period})")
            }
            ReasonKind::Bars => {
                format!("held for {} bars", self.exit_after.unwrap_or_default())
            }
            _ => format!("trailing stop {}%", pct(self.trailing_pct)),
        };
        Reason::new(kind, text)
    }

    /// Leave the orders that open a position in `inst` out of `intents` while it waits after an exit.
    fn hold_back(&mut self, inst: &InstrumentId, intents: &mut Vec<OrderIntent>) {
        let (Some(wait), Some(state)) = (self.wait_after, self.states.get_mut(inst)) else {
            return;
        };
        if state.since_exit.is_none_or(|bars| bars > wait) {
            return;
        }
        let entry = self.direction.entry();
        let before = intents.len();
        intents.retain(|i| {
            !matches!(i, OrderIntent::Submit { instrument, side, .. } if instrument == inst && *side == entry)
        });
        if intents.len() < before && !std::mem::replace(&mut state.left_out, true) {
            self.left_out += 1;
        }
    }
}

impl Strategy for TrailingStopStrategy {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn on_event(
        &mut self,
        env: &EventEnvelope<MarketEvent>,
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        self.own.clear();
        let mut intents = self.inner.on_event(env, ctx);
        let Some((high, low, close)) = event_high_low_close(&env.payload) else {
            return intents;
        };
        let inst = env.payload.instrument();
        let held = self.held(ctx, inst);
        let state = self.states.entry(inst.clone()).or_default();
        state.since_exit = state.since_exit.map(|bars| bars.saturating_add(1));
        if let Some((_, period)) = self.atr
            && let (Some(h), Some(l), Some(c)) = (high.to_f64(), low.to_f64(), close.to_f64())
        {
            state
                .atr
                .get_or_insert_with(|| AtrState::new(period))
                .update(h, l, c);
        }

        let Some(qty) = held else {
            (state.trail, state.held_bars) = (None, 0);
            self.hold_back(inst, &mut intents);
            return intents;
        };
        state.held_bars = state.held_bars.saturating_add(1);
        let too_long = self.exit_after.is_some_and(|bars| state.held_bars >= bars);
        let stopped = self
            .advance(inst, close)
            .is_some_and(|stop| match self.direction {
                Direction::Long => close < stop,
                Direction::Short => close > stop,
            });
        let far = self.far_from_entry(ctx, inst, close);
        // When several hold, the fixed stop is named, then the one that follows the price, then the target.
        let trail = self.states.get(inst).and_then(|state| state.trail);
        let kind = far
            .filter(|kind| *kind == ReasonKind::StopLoss)
            .or_else(|| trail.filter(|_| stopped).map(|trail| trail.by))
            .or(far)
            .or(too_long.then_some(ReasonKind::Bars));
        let Some(kind) = kind else {
            self.hold_back(inst, &mut intents);
            return intents;
        };

        intents
            .retain(|i| !matches!(i, OrderIntent::Submit { instrument, .. } if instrument == inst));
        // ponytail: assumes the fill reaches the ledger before the next event, as in paper, or that
        // the broker drops an order that repeats an unfinished one, as in a backtest. A venue that
        // does neither needs in-flight tracking here, or this sells twice.
        self.seq = self.seq.saturating_add(1);
        let id = format!("{}-stop-{}", self.inner.name(), self.seq);
        self.own.push((id.clone(), self.reason(kind)));
        intents.push(OrderIntent::Submit {
            client_order_id: id,
            instrument: inst.clone(),
            side: self.direction.exit(),
            qty: Qty::new(qty),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        });
        intents
    }

    fn reasons(&self) -> Reasons {
        let mut all = self.inner.reasons();
        all.extend(self.own.iter().cloned());
        all
    }

    fn on_bars_end(
        &mut self,
        now_ns: i64,
        waiting: &[OpenOrder],
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        self.inner.on_bars_end(now_ns, waiting, ctx)
    }

    fn on_execution(&mut self, env: &EventEnvelope<ExecutionEvent>, ctx: &StrategyContext<'_>) {
        // Start the trail on the entry event itself, so its close counts towards the highest.
        if let ExecutionEvent::Filled(fill) = &env.payload
            && self.held(ctx, &fill.instrument).is_some()
            && let Some(close) = ctx.last_price(&fill.instrument)
        {
            self.advance(&fill.instrument, close.as_decimal());
        }
        if let ExecutionEvent::Filled(fill) = &env.payload
            && fill.side == self.direction.exit()
        {
            let state = self.states.entry(fill.instrument.clone()).or_default();
            (state.since_exit, state.left_out) = (Some(0), false);
        }
        self.inner.on_execution(env, ctx);
    }

    fn on_staged(&mut self, id: &str, waits_as: &str) {
        self.inner.on_staged(id, waits_as);
    }

    fn on_reference(&mut self, bar: &Bar) {
        self.inner.on_reference(bar);
    }

    fn set_order_prefix(&mut self, prefix: &str) {
        self.inner.set_order_prefix(prefix);
    }

    // The stops and the numbers of bars follow from the bars and the account's fills.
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
        let since = self.states.get(instrument)?.since_exit?;
        // A signal counts again on the first bar after the ones that are left out.
        let left = self.wait_after?.saturating_add(1).checked_sub(since)?;
        Some(left).filter(|left| *left > 0)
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
        if let (Some(wait), 1..) = (self.wait_after, self.left_out) {
            let (order, closed) = match self.direction {
                Direction::Long => ("buy", "sale"),
                Direction::Short => ("short sale", "purchase"),
            };
            let (left_out, plural) = (self.left_out, if self.left_out == 1 { "" } else { "s" });
            all.push(format!(
                "wait_after_exit = {wait} left out a {order} after {left_out} {closed}{plural}"
            ));
        }
        all
    }

    fn clear_warnings(&mut self) {
        self.left_out = 0;
        self.inner.clear_warnings();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::costs::CostModel;
    use crate::ledger::PortfolioLedger;
    use crate::replay::{ReplayConfig, run_replay};
    use crate::sim::FillTiming;
    use crate::toml_strategy::parse_toml_strategy;
    use rust_decimal_macros::dec;
    use stockwise_bus::{EventPriority, MonotonicSeq, SimulatedClock};
    use stockwise_types::{Currency, Fill, Money, Price, RiskLimits, Side};

    fn px(v: Decimal) -> Price {
        Price::try_new(v).unwrap()
    }

    fn bar(inst: &InstrumentId, ts: i64, high: Decimal, low: Decimal, close: Decimal) -> Bar {
        Bar {
            instrument: inst.clone(),
            open_ts_ns: ts,
            close_ts_ns: ts,
            open: px(close),
            high: px(high),
            low: px(low),
            close: px(close),
            volume: dec!(1000),
        }
    }

    fn order(inst: &InstrumentId, side: Side, qty: Decimal) -> OrderIntent {
        OrderIntent::Submit {
            client_order_id: "inner".into(),
            instrument: inst.clone(),
            side,
            qty: Qty::new(qty),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        }
    }

    /// Emits the same orders on every event.
    struct Always(Vec<OrderIntent>);

    impl Strategy for Always {
        fn name(&self) -> &str {
            "t"
        }

        fn on_event(
            &mut self,
            _env: &EventEnvelope<MarketEvent>,
            _ctx: &StrategyContext<'_>,
        ) -> Vec<OrderIntent> {
            self.0.clone()
        }
    }

    /// Buys one unit whenever flat.
    struct BuyWhenFlat;

    impl Strategy for BuyWhenFlat {
        fn name(&self) -> &str {
            "t"
        }

        fn on_event(
            &mut self,
            env: &EventEnvelope<MarketEvent>,
            ctx: &StrategyContext<'_>,
        ) -> Vec<OrderIntent> {
            let inst = env.payload.instrument();
            match Direction::Long.held(ctx, inst) > Decimal::ZERO {
                true => Vec::new(),
                false => vec![order(inst, Side::Buy, dec!(1))],
            }
        }
    }

    struct Rig {
        strat: TrailingStopStrategy,
        ledger: PortfolioLedger,
        prices: BTreeMap<InstrumentId, Price>,
        clock: SimulatedClock,
    }

    impl Rig {
        fn new(pct: Option<Decimal>, atr: Option<(f64, usize)>, inner: Vec<OrderIntent>) -> Self {
            Self {
                strat: TrailingStopStrategy::new(Box::new(Always(inner)), pct, atr),
                ledger: PortfolioLedger::new(),
                prices: BTreeMap::new(),
                clock: SimulatedClock::new(0),
            }
        }

        fn event(&mut self, event: MarketEvent, close: Decimal) -> Vec<OrderIntent> {
            self.prices.insert(event.instrument().clone(), px(close));
            let env = EventEnvelope::new(MonotonicSeq(1), 1, EventPriority::Market, event);
            let ctx = StrategyContext::new(&self.clock, &self.ledger, &self.prices);
            self.strat.on_event(&env, &ctx)
        }

        fn bar(
            &mut self,
            i: &InstrumentId,
            h: Decimal,
            l: Decimal,
            c: Decimal,
        ) -> Vec<OrderIntent> {
            self.event(MarketEvent::Bar(bar(i, 1, h, l, c)), c)
        }

        fn close(&mut self, inst: &InstrumentId, c: Decimal) -> Vec<OrderIntent> {
            self.bar(inst, c, c, c)
        }

        /// Fill at the last price, as the backplanes do for a market order.
        fn fill(&mut self, inst: &InstrumentId, side: Side, qty: Decimal) {
            let fill = Fill {
                client_order_id: "x".into(),
                venue_order_id: "x".into(),
                instrument: inst.clone(),
                side,
                fill_price: self.prices[inst],
                fill_qty: Qty::new(qty),
                fee: Money::new(Decimal::ZERO, Currency::USD),
                ts_ns: 1,
            };
            self.ledger
                .apply_fill(&fill, Currency::USD, Decimal::ONE)
                .unwrap();
            let env = EventEnvelope::new(
                MonotonicSeq(1),
                1,
                EventPriority::Execution,
                ExecutionEvent::Filled(fill),
            );
            let ctx = StrategyContext::new(&self.clock, &self.ledger, &self.prices);
            self.strat.on_execution(&env, &ctx);
        }
    }

    fn sold(intents: &[OrderIntent]) -> Option<(String, Decimal)> {
        match intents {
            [] => None,
            [
                OrderIntent::Submit {
                    instrument,
                    side: Side::Sell,
                    qty,
                    order_type: OrderType::Market,
                    ..
                },
            ] => Some((instrument.to_string(), qty.as_decimal())),
            other => panic!("unexpected intents: {other:?}"),
        }
    }

    fn aapl() -> InstrumentId {
        "ALPACA:AAPL".parse().unwrap()
    }

    fn cfg() -> ReplayConfig {
        ReplayConfig {
            initial_cash: Money::new(dec!(100000), Currency::USD),
            cost_model: CostModel::none(),
            risk_limits: RiskLimits {
                max_order_notional: dec!(50000),
                max_position_weight_pct: dec!(50),
                max_daily_loss: dec!(10000),
                kill_switch_armed: false,
            },
            allow_short: false,
            fill_timing: crate::sim::FillTiming::default(),
            fill_model: crate::FillModel::Fixed,
            dividends: Default::default(),
        }
    }

    fn closes(closes: &[Decimal]) -> Vec<MarketEvent> {
        closes
            .iter()
            .zip(1..)
            .map(|(&c, ts)| MarketEvent::Bar(bar(&aapl(), ts * 1_000, c, c, c)))
            .collect()
    }

    #[test]
    fn percent_stop_trails_the_highest_close_and_sells_everything() {
        let i = aapl();
        let mut rig = Rig::new(Some(dec!(10)), None, vec![]);
        rig.close(&i, dec!(100));
        rig.fill(&i, Side::Buy, dec!(3));
        // Entry close 100 -> stop 90. A bar's high does not count, only its close.
        assert_eq!(sold(&rig.bar(&i, dec!(150), dec!(80), dec!(90))), None);
        assert_eq!(sold(&rig.close(&i, dec!(120))), None); // stop 108
        assert_eq!(sold(&rig.close(&i, dec!(108))), None);
        assert_eq!(
            sold(&rig.close(&i, dec!(107.99))),
            Some((i.to_string(), dec!(3)))
        );
    }

    #[test]
    fn entry_close_counts_as_the_first_high() {
        let i = aapl();
        let mut rig = Rig::new(Some(dec!(10)), None, vec![]);
        rig.close(&i, dec!(500)); // before entry: must not count
        rig.close(&i, dec!(100));
        rig.fill(&i, Side::Buy, dec!(1));
        assert_eq!(
            sold(&rig.close(&i, dec!(89))),
            Some((i.to_string(), dec!(1)))
        );
    }

    #[test]
    fn atr_stop_matches_hand_computed_levels_and_never_widens() {
        let i = aapl();
        let mut rig = Rig::new(None, Some((2.0, 2)), vec![]);
        rig.bar(&i, dec!(101), dec!(99), dec!(100)); // TR 2
        rig.bar(&i, dec!(102), dec!(100), dec!(101)); // TR 2, ATR 2
        rig.fill(&i, Side::Buy, dec!(1)); // stop 101 - 4 = 97
        // TR 5, ATR 3.5, stop 105 - 7 = 98.
        assert_eq!(sold(&rig.bar(&i, dec!(106), dec!(104), dec!(105))), None);
        // TR 8, ATR 5.75 would put the stop at 93.5; it stays at 98.
        assert_eq!(sold(&rig.bar(&i, dec!(99), dec!(97), dec!(98))), None);
        // TR 2, ATR 3.875 would put the stop at 97.25; 97.5 is below the kept 98.
        assert_eq!(
            sold(&rig.bar(&i, dec!(98), dec!(96), dec!(97.5))),
            Some((i.to_string(), dec!(1)))
        );
    }

    #[test]
    fn tighter_stop_wins_and_percent_covers_atr_warm_up() {
        let i = aapl();
        for (pct, mult) in [(dec!(4), 50.0), (dec!(50), 2.0)] {
            // At entry: ATR 2, close 100. Stops are 96 and 0, then 50 and 96.
            let mut rig = Rig::new(Some(pct), Some((mult, 1)), vec![]);
            rig.bar(&i, dec!(101), dec!(99), dec!(100));
            rig.fill(&i, Side::Buy, dec!(1));
            assert_eq!(sold(&rig.close(&i, dec!(96))), None);
            assert!(sold(&rig.close(&i, dec!(95.9))).is_some());
        }

        let mut rig = Rig::new(Some(dec!(10)), Some((1.0, 14)), vec![]);
        rig.close(&i, dec!(100));
        rig.fill(&i, Side::Buy, dec!(1));
        assert_eq!(sold(&rig.close(&i, dec!(91))), None);
        assert!(sold(&rig.close(&i, dec!(89))).is_some());
    }

    #[test]
    fn instruments_trail_independently() {
        let (a, b) = (aapl(), "ALPACA:NVDA".parse().unwrap());
        let mut rig = Rig::new(Some(dec!(10)), None, vec![]);
        for (inst, qty) in [(&a, dec!(1)), (&b, dec!(2))] {
            rig.close(inst, dec!(100));
            rig.fill(inst, Side::Buy, qty);
        }
        rig.close(&a, dec!(200)); // a: stop 180, b: stop 90
        assert_eq!(sold(&rig.close(&b, dec!(95))), None);
        assert_eq!(
            sold(&rig.close(&a, dec!(170))),
            Some((a.to_string(), dec!(1)))
        );
        assert_eq!(
            sold(&rig.close(&b, dec!(89))),
            Some((b.to_string(), dec!(2)))
        );
    }

    #[test]
    fn ticks_drive_the_stop_too() {
        let i = aapl();
        let mut rig = Rig::new(Some(dec!(10)), None, vec![]);
        let tick = |p: Decimal| {
            MarketEvent::Tick(stockwise_types::Tick {
                instrument: aapl(),
                ts_ns: 1,
                last: px(p),
                bid: None,
                ask: None,
                size: Qty::new(dec!(0)),
                session: stockwise_types::SessionState::Regular,
            })
        };
        rig.event(tick(dec!(100)), dec!(100));
        rig.fill(&i, Side::Buy, dec!(1));
        assert_eq!(sold(&rig.event(tick(dec!(90)), dec!(90))), None);
        assert!(sold(&rig.event(tick(dec!(89)), dec!(89))).is_some());
    }

    #[test]
    fn stop_replaces_the_inner_orders_for_that_instrument_only() {
        let (a, b): (InstrumentId, InstrumentId) = (aapl(), "ALPACA:NVDA".parse().unwrap());
        for side in [Side::Buy, Side::Sell] {
            let other = order(&b, Side::Buy, dec!(7));
            let inner = vec![order(&a, side, dec!(5)), other.clone()];
            let mut rig = Rig::new(Some(dec!(10)), None, inner.clone());
            rig.close(&a, dec!(100));
            rig.fill(&a, Side::Buy, dec!(5));
            assert_eq!(rig.close(&a, dec!(95)), inner);
            let out = rig.close(&a, dec!(80));
            assert_eq!(out[0], other);
            assert_eq!(sold(&out[1..]), Some((a.to_string(), dec!(5))));
        }
    }

    #[test]
    fn position_closed_by_the_inner_strategy_resets_the_trail() {
        let i = aapl();
        let mut rig = Rig::new(Some(dec!(10)), None, vec![]);
        rig.close(&i, dec!(200));
        rig.fill(&i, Side::Buy, dec!(1));
        rig.fill(&i, Side::Sell, dec!(1));
        assert_eq!(sold(&rig.close(&i, dec!(100))), None);
        rig.fill(&i, Side::Buy, dec!(1));
        assert_eq!(sold(&rig.close(&i, dec!(95))), None); // new stop 90, not 180
    }

    #[test]
    fn short_positions_are_left_alone() {
        let i = aapl();
        let mut rig = Rig::new(Some(dec!(10)), Some((1.0, 1)), vec![]);
        rig.close(&i, dec!(100));
        rig.fill(&i, Side::Sell, dec!(1));
        for c in [dec!(50), dec!(200), dec!(20)] {
            assert_eq!(sold(&rig.close(&i, c)), None);
        }
    }

    #[test]
    fn replay_rebuys_from_the_next_event_with_a_fresh_stop() {
        let mut s = TrailingStopStrategy::new(Box::new(BuyWhenFlat), Some(dec!(10)), None);
        let events = closes(&[
            dec!(100),
            dec!(80),
            dec!(75),
            dec!(70),
            dec!(60),
            dec!(50),
            dec!(44),
            dec!(43),
        ]);
        let fills = run_replay(&mut s, &events, &cfg()).unwrap().fills;
        let got: Vec<_> = fills
            .iter()
            .map(|f| (f.side, f.fill_price.as_decimal()))
            .collect();
        // Each order fills at the next open. Bought at 80: stop 72, so 75 holds and 70 exits.
        // Bought again at 50: stop 45, so 44 exits.
        assert_eq!(
            got,
            [
                (Side::Buy, dec!(80)),
                (Side::Sell, dec!(60)),
                (Side::Buy, dec!(50)),
                (Side::Sell, dec!(43)),
            ]
        );
    }

    #[test]
    fn replay_fills_the_toml_stop_on_the_bar_after_the_one_that_broke_it() {
        let toml = "name = 'bo'\nkind = 'breakout'\norder_qty = '2'\nlookback = 4\n";
        let events = closes(&[
            dec!(90),
            dec!(95),
            dec!(100),
            dec!(100),
            dec!(110), // breakout buy
            dec!(120), // bought here, stop 108
            dec!(109),
            dec!(107), // exit; still above the 4-bar low, so breakout alone would hold
            dec!(107), // sold here
        ]);
        let mut plain = parse_toml_strategy(toml).unwrap();
        let r = run_replay(plain.as_mut(), &events, &cfg()).unwrap();
        assert_eq!(r.fills.len(), 1);

        let mut stopped =
            parse_toml_strategy(&format!("{toml}trailing_stop_pct = '10'\n")).unwrap();
        let r = run_replay(stopped.as_mut(), &events, &cfg()).unwrap();
        assert_eq!(r.fills.len(), 2);
        let exit = &r.fills[1];
        assert_eq!(exit.client_order_id, "bo-stop-1");
        assert_eq!(exit.side, Side::Sell);
        assert_eq!(exit.fill_qty.as_decimal(), dec!(2));
        assert_eq!(exit.fill_price.as_decimal(), dec!(107));
        assert_eq!(exit.ts_ns, 9_000);
        assert_eq!(r.final_equity, dec!(99974));
    }

    /// `(event, side)` of every fill of a strategy that buys above 100, counted from 1.
    fn above_100(exits: &str, prices: &[Decimal], fill_timing: FillTiming) -> Vec<(i64, Side)> {
        let toml = format!(
            "name = 'r'\nkind = 'rules'\norder_qty = '1'\nentry = ['close > 100']\n\
             exit = ['close < 50']\n{exits}"
        );
        let mut strategy = parse_toml_strategy(&toml).unwrap();
        let cfg = ReplayConfig {
            fill_timing,
            ..cfg()
        };
        let fills = run_replay(strategy.as_mut(), &closes(prices), &cfg)
            .unwrap()
            .fills;
        fills.iter().map(|f| (f.ts_ns / 1_000, f.side)).collect()
    }

    #[test]
    fn a_position_is_sold_after_the_set_number_of_bars() {
        use Side::{Buy, Sell};
        let mut prices = vec![dec!(100)];
        prices.extend([dec!(101); 8]);
        // Signal on bar 2 and bought at the open of bar 3, the first bar held. Bar 4 is the second, so
        // it is sold at the open of bar 5. That bar gives the next signal, and the count starts again.
        assert_eq!(
            above_100("exit_after_bars = 2", &prices, FillTiming::NextOpen),
            [(3, Buy), (5, Sell), (6, Buy), (8, Sell), (9, Buy)]
        );
        // Bought at the close of bar 2, so bar 3 is the first one held.
        assert_eq!(
            above_100("exit_after_bars = 2", &prices, FillTiming::SameClose),
            [(2, Buy), (4, Sell), (5, Buy), (7, Sell), (8, Buy)]
        );
        assert_eq!(
            above_100("exit_after_bars = 1", &prices[..5], FillTiming::NextOpen),
            [(3, Buy), (4, Sell), (5, Buy)]
        );
    }

    #[test]
    fn whichever_exit_comes_first_sells_and_starts_the_count_again() {
        use Side::{Buy, Sell};
        let prices = [101, 101, 80, 80, 101, 101, 101, 101, 101].map(Decimal::from);
        // Bought on bar 2. Bar 3 breaks the stop, long before four bars are over. Bought again on bar
        // 6, so bar 9 is the fourth and nothing is sold before the end.
        let both = "exit_after_bars = 4\ntrailing_stop_pct = '10'";
        assert_eq!(
            above_100(both, &prices, FillTiming::NextOpen),
            [(2, Buy), (4, Sell), (6, Buy)]
        );
    }

    #[test]
    fn a_stop_and_a_target_count_from_the_price_paid() {
        use Side::{Buy, Sell};
        let on = |exits: &str, prices: &[Decimal]| above_100(exits, prices, FillTiming::NextOpen);
        // Bought at 101 on bar 2, so the stop is 90.9, whatever the highest close was.
        let falls = [
            dec!(101),
            dec!(101),
            dec!(140),
            dec!(90.91),
            dec!(90.9),
            dec!(90),
        ];
        assert_eq!(on("stop_loss_pct = '10'", &falls), [(2, Buy), (6, Sell)]);
        assert_eq!(on("stop_loss_pct = '10'", &falls[..5]), [(2, Buy)]);
        // The target is 111.1. The sale is at the next open, here far below it.
        let rises = [dec!(101), dec!(101), dec!(111.09), dec!(111.1), dec!(99)];
        assert_eq!(on("take_profit_pct = '10'", &rises), [(2, Buy), (5, Sell)]);
        assert_eq!(on("take_profit_pct = '10'", &rises[..4]), [(2, Buy)]);
        // Together, and with a trailing stop, whichever comes first sells.
        let both = "stop_loss_pct = '10'\ntake_profit_pct = '10'";
        assert_eq!(on(both, &falls)[..2], [(2, Buy), (4, Sell)]);
        let all = format!("{both}\ntrailing_stop_pct = '3'");
        let slips = [dec!(101), dec!(101), dec!(105), dec!(101), dec!(99)];
        assert_eq!(on(&all, &slips), [(2, Buy), (5, Sell)]);
        assert_eq!(on(both, &slips), [(2, Buy)]);
    }

    #[test]
    fn the_price_paid_is_the_average_of_all_buys_without_charges() {
        let i = aapl();
        let mut rig = Rig::new(None, None, vec![]);
        rig.strat = rig.strat.with_stop_loss(dec!(10));
        rig.close(&i, dec!(100));
        rig.fill(&i, Side::Buy, dec!(1));
        rig.close(&i, dec!(120));
        rig.fill(&i, Side::Buy, dec!(3)); // paid 115 on average, stop 103.5
        assert_eq!(sold(&rig.close(&i, dec!(103.51))), None);
        assert_eq!(
            sold(&rig.close(&i, dec!(103.5))),
            Some((i.to_string(), dec!(4)))
        );
    }

    #[test]
    fn stops_that_are_never_reached_change_nothing() {
        // Long waves that cross 100 and 50 many times.
        let prices: Vec<Decimal> = (0..400)
            .map(|n: i64| Decimal::from(40 + (n * 7 % 90 - 45).abs() * 2))
            .collect();
        let plain = above_100("", &prices, FillTiming::NextOpen);
        assert!(plain.len() > 6, "{plain:?}");
        let far = "stop_loss_pct = '99.9'\ntake_profit_pct = '99999'";
        assert_eq!(above_100(far, &prices, FillTiming::NextOpen), plain);
    }

    #[test]
    fn it_waits_after_a_sale_and_says_so() {
        use Side::{Buy, Sell};
        let prices = [dec!(101); 12];
        let on = |exits: &str, timing| above_100(exits, &prices, timing);
        // Sold at the open of bar 4, which gives the next signal without a wait.
        let one = "exit_after_bars = 2";
        assert_eq!(
            on(one, FillTiming::NextOpen)[..3],
            [(2, Buy), (4, Sell), (5, Buy)]
        );
        // The signals of bars 4, 5 and 6 do not count, that of bar 7 does.
        let wait = "exit_after_bars = 2\nwait_after_exit = 3";
        assert_eq!(
            on(wait, FillTiming::NextOpen),
            [(2, Buy), (4, Sell), (8, Buy), (10, Sell)]
        );
        // Sold at the close of bar 3, so bar 4 is the first one after it.
        assert_eq!(
            on(wait, FillTiming::SameClose)[..3],
            [(1, Buy), (3, Sell), (7, Buy)]
        );
    }

    #[test]
    fn a_wait_holds_back_buys_of_that_share_only_and_counts_the_sales() {
        let (a, b): (InstrumentId, InstrumentId) = (aapl(), "ALPACA:NVDA".parse().unwrap());
        let (buy, other) = (order(&a, Side::Buy, dec!(1)), order(&b, Side::Buy, dec!(1)));
        let sell = order(&a, Side::Sell, dec!(1));
        let mut rig = Rig::new(None, None, vec![buy.clone(), sell.clone(), other.clone()]);
        rig.strat = rig.strat.with_wait_after_exit(2);
        assert_eq!(rig.close(&a, dec!(100)).len(), 3);
        assert_eq!(rig.strat.bars_to_wait(&a), None);
        rig.fill(&a, Side::Buy, dec!(2));
        // It also waits after a sale that the strategy itself decided, and of a part.
        rig.fill(&a, Side::Sell, dec!(1));
        assert_eq!(rig.close(&a, dec!(100)), [sell.clone(), other.clone()]);
        rig.fill(&a, Side::Sell, dec!(1));
        assert_eq!(rig.close(&a, dec!(100)), [sell.clone(), other.clone()]);
        assert_eq!(rig.strat.bars_to_wait(&a), Some(2));
        // A bar of another share does not count.
        rig.close(&b, dec!(100));
        assert_eq!(rig.strat.bars_to_wait(&a), Some(2));
        assert_eq!(rig.close(&a, dec!(100)), [sell, other]);
        assert_eq!(rig.strat.bars_to_wait(&a), Some(1));
        assert_eq!(rig.close(&a, dec!(100)).len(), 3);
        assert_eq!(rig.strat.bars_to_wait(&a), None);
        let said = "wait_after_exit = 2 left out a buy after 2 sales";
        assert_eq!(rig.strat.left_out(), [said]);
        rig.strat.clear_warnings();
        assert!(rig.strat.left_out().is_empty());
    }
}
