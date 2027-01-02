//! Deterministic built-in trading strategies implementing [`Strategy`].

use crate::extension::ExtensionState;
use crate::indicators::{RsiState, SmaState};
use crate::reason::{Reasons, of_signal};
use crate::short::Direction;
use crate::strategy::{Strategy, StrategyContext};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::{BTreeMap, VecDeque};
use stockwise_bus::EventEnvelope;
use stockwise_types::{InstrumentId, MarketEvent, OrderIntent, OrderType, Qty, Side, TimeInForce};

/// Extract a reference close/last price from a normalized [`MarketEvent`].
#[must_use]
pub fn event_price_f64(event: &MarketEvent) -> Option<f64> {
    let dec = match event {
        MarketEvent::Bar(bar) => bar.close.as_decimal(),
        MarketEvent::Tick(tick) => tick.last.as_decimal(),
        MarketEvent::BookSnapshot(book) => book.mid()?,
    };
    dec.to_f64().filter(|v| v.is_finite())
}

/// High, low and close of an event. A tick or a book counts as a bar with one price.
pub(crate) fn event_high_low_close(event: &MarketEvent) -> Option<(Decimal, Decimal, Decimal)> {
    let price = match event {
        MarketEvent::Bar(bar) => {
            return Some((
                bar.high.as_decimal(),
                bar.low.as_decimal(),
                bar.close.as_decimal(),
            ));
        }
        MarketEvent::Tick(tick) => tick.last.as_decimal(),
        MarketEvent::BookSnapshot(book) => book.mid()?,
    };
    Some((price, price, price))
}

pub(crate) fn next_order_id(prefix: &str, seq: &mut u64) -> String {
    *seq = seq.saturating_add(1);
    format!("{prefix}-{seq}")
}

pub(crate) fn market_submit(
    id: String,
    instrument: InstrumentId,
    side: Side,
    qty: Qty,
) -> OrderIntent {
    OrderIntent::Submit {
        client_order_id: id,
        instrument,
        side,
        qty,
        order_type: OrderType::Market,
        tif: TimeInForce::Ioc,
    }
}

/// The order of a built-in strategy for a signal to go `up` or `down`: open a position when it has none its
/// way, and close all of it on the opposite signal.
fn act(
    name: &str,
    seq: &mut u64,
    (direction, order_qty, up, down): (Direction, Qty, bool, bool),
    instrument: InstrumentId,
    ctx: &StrategyContext<'_>,
) -> Vec<OrderIntent> {
    let held = direction.held(ctx, &instrument);
    let (enter, leave) = direction.signals(up, down);
    let (side, qty) = if enter && held <= Decimal::ZERO {
        (direction.entry(), order_qty)
    } else if leave && held > Decimal::ZERO {
        (direction.exit(), Qty::new(held))
    } else {
        return Vec::new();
    };
    vec![market_submit(
        next_order_id(name, seq),
        instrument,
        side,
        qty,
    )]
}

#[derive(Debug, Clone)]
struct SmaCrossState {
    fast: SmaState,
    slow: SmaState,
    prev_fast_above: Option<bool>,
}

/// Fast/slow Simple Moving Average crossover strategy.
#[derive(Debug, Clone)]
pub struct SmaCrossStrategy {
    name: String,
    fast_period: usize,
    slow_period: usize,
    order_qty: Qty,
    direction: Direction,
    seq: u64,
    reasons: Reasons,
    states: BTreeMap<InstrumentId, SmaCrossState>,
}

impl SmaCrossStrategy {
    /// Construct an SMA crossover strategy with custom name, periods, and order quantity.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        fast_period: usize,
        slow_period: usize,
        order_qty: Qty,
    ) -> Self {
        Self {
            name: name.into(),
            fast_period,
            slow_period,
            order_qty,
            direction: Direction::Long,
            seq: 0,
            reasons: Reasons::new(),
            states: BTreeMap::new(),
        }
    }

    /// The order for a signal to go up or down.
    fn act(
        &mut self,
        up: bool,
        down: bool,
        instrument: InstrumentId,
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        let own = (self.direction, self.order_qty, up, down);
        let orders = act(&self.name, &mut self.seq, own, instrument, ctx);
        if !orders.is_empty() {
            let text = format!(
                "sma({}) crosses {} sma({})",
                self.fast_period,
                if up { "above" } else { "below" },
                self.slow_period
            );
            self.reasons = of_signal(&orders, self.direction, &text);
        }
        orders
    }

    /// Trade the opposite signals: sell short where it would sell, and buy back where it would buy.
    #[must_use]
    pub const fn with_direction(mut self, direction: Direction) -> Self {
        self.direction = direction;
        self
    }

    /// Default `"sma-cross"` preset (`fast = 10`, `slow = 30`).
    #[must_use]
    pub fn default_with_qty(order_qty: Qty) -> Self {
        Self::new("sma-cross", 10, 30, order_qty)
    }
}

impl Strategy for SmaCrossStrategy {
    fn reasons(&self) -> Reasons {
        self.reasons.clone()
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn on_event(
        &mut self,
        env: &EventEnvelope<MarketEvent>,
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        self.reasons.clear();
        if self.fast_period == 0
            || self.slow_period == 0
            || self.fast_period >= self.slow_period
            || self.order_qty.as_decimal() <= Decimal::ZERO
        {
            return Vec::new();
        }
        let Some(price) = event_price_f64(&env.payload) else {
            return Vec::new();
        };
        let inst = env.payload.instrument().clone();
        let state = self
            .states
            .entry(inst.clone())
            .or_insert_with(|| SmaCrossState {
                fast: SmaState::new(self.fast_period),
                slow: SmaState::new(self.slow_period),
                prev_fast_above: None,
            });
        let fast_val = state.fast.update(price);
        let slow_val = state.slow.update(price);
        let (Some(f), Some(s)) = (fast_val, slow_val) else {
            return Vec::new();
        };
        let fast_above = f > s;
        let prev = state.prev_fast_above.replace(fast_above);
        let Some(was_above) = prev else {
            return Vec::new();
        };
        self.act(
            fast_above && !was_above,
            !fast_above && was_above,
            inst,
            ctx,
        )
    }
}

/// Wilder RSI mean-reversion strategy.
#[derive(Debug, Clone)]
pub struct RsiReversionStrategy {
    name: String,
    period: usize,
    oversold: f64,
    overbought: f64,
    order_qty: Qty,
    direction: Direction,
    seq: u64,
    reasons: Reasons,
    states: BTreeMap<InstrumentId, RsiState>,
}

impl RsiReversionStrategy {
    /// Construct an RSI mean-reversion strategy with custom thresholds and order quantity.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        period: usize,
        oversold: f64,
        overbought: f64,
        order_qty: Qty,
    ) -> Self {
        Self {
            name: name.into(),
            period,
            oversold,
            overbought,
            order_qty,
            direction: Direction::Long,
            seq: 0,
            reasons: Reasons::new(),
            states: BTreeMap::new(),
        }
    }

    /// The order for a signal to go up or down.
    fn act(
        &mut self,
        up: bool,
        down: bool,
        instrument: InstrumentId,
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        let own = (self.direction, self.order_qty, up, down);
        let orders = act(&self.name, &mut self.seq, own, instrument, ctx);
        if !orders.is_empty() {
            let text = if up {
                format!("rsi({}) <= {}", self.period, self.oversold)
            } else {
                format!("rsi({}) >= {}", self.period, self.overbought)
            };
            self.reasons = of_signal(&orders, self.direction, &text);
        }
        orders
    }

    /// Trade the opposite signals: sell short where it would sell, and buy back where it would buy.
    #[must_use]
    pub const fn with_direction(mut self, direction: Direction) -> Self {
        self.direction = direction;
        self
    }

    /// Default `"rsi-reversion"` preset (`period = 14`, `oversold = 30`, `overbought = 70`).
    #[must_use]
    pub fn default_with_qty(order_qty: Qty) -> Self {
        Self::new("rsi-reversion", 14, 30.0, 70.0, order_qty)
    }
}

impl Strategy for RsiReversionStrategy {
    fn reasons(&self) -> Reasons {
        self.reasons.clone()
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn on_event(
        &mut self,
        env: &EventEnvelope<MarketEvent>,
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        self.reasons.clear();
        if self.period == 0 || self.order_qty.as_decimal() <= Decimal::ZERO {
            return Vec::new();
        }
        let Some(price) = event_price_f64(&env.payload) else {
            return Vec::new();
        };
        let inst = env.payload.instrument().clone();
        let state = self
            .states
            .entry(inst.clone())
            .or_insert_with(|| RsiState::new(self.period));
        let Some(rsi) = state.update(price) else {
            return Vec::new();
        };
        self.act(rsi <= self.oversold, rsi >= self.overbought, inst, ctx)
    }
}

#[derive(Debug, Clone)]
struct BreakoutWindow {
    highs: VecDeque<Decimal>,
    lows: VecDeque<Decimal>,
    extension: ExtensionState,
}

/// Donchian-style channel breakout strategy with zero lookahead.
#[derive(Debug, Clone)]
pub struct BreakoutStrategy {
    name: String,
    lookback: usize,
    max_extension: Option<f64>,
    order_qty: Qty,
    direction: Direction,
    seq: u64,
    reasons: Reasons,
    windows: BTreeMap<InstrumentId, BreakoutWindow>,
}

impl BreakoutStrategy {
    /// Construct a channel breakout strategy with the given prior `lookback` window.
    #[must_use]
    pub fn new(name: impl Into<String>, lookback: usize, order_qty: Qty) -> Self {
        Self {
            name: name.into(),
            lookback,
            max_extension: None,
            order_qty,
            direction: Direction::Long,
            seq: 0,
            reasons: Reasons::new(),
            windows: BTreeMap::new(),
        }
    }

    /// The order for a signal to go up or down.
    fn act(
        &mut self,
        up: bool,
        down: bool,
        instrument: InstrumentId,
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        let own = (self.direction, self.order_qty, up, down);
        let orders = act(&self.name, &mut self.seq, own, instrument, ctx);
        if !orders.is_empty() {
            let text = if up {
                format!("close > highest({})", self.lookback)
            } else {
                format!("close < lowest({})", self.lookback)
            };
            self.reasons = of_signal(&orders, self.direction, &text);
        }
        orders
    }

    /// Trade the opposite signals: sell short where it would sell, and buy back where it would buy.
    #[must_use]
    pub const fn with_direction(mut self, direction: Direction) -> Self {
        self.direction = direction;
        self
    }

    /// Open no position while the close is more than `atrs` `atr(14)` beyond `sma(50)`, on the side of the breakout.
    /// Until both are known it opens none.
    #[must_use]
    pub const fn with_max_extension(mut self, atrs: f64) -> Self {
        self.max_extension = Some(atrs);
        self
    }

    /// Default `"breakout"` preset (`lookback = 20`).
    #[must_use]
    pub fn default_with_qty(order_qty: Qty) -> Self {
        Self::new("breakout", 20, order_qty)
    }
}

impl Strategy for BreakoutStrategy {
    fn reasons(&self) -> Reasons {
        self.reasons.clone()
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn on_event(
        &mut self,
        env: &EventEnvelope<MarketEvent>,
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        self.reasons.clear();
        if self.lookback == 0 || self.order_qty.as_decimal() <= Decimal::ZERO {
            return Vec::new();
        }
        let Some((high, low, close)) = event_high_low_close(&env.payload) else {
            return Vec::new();
        };
        let inst = env.payload.instrument().clone();
        let win = self
            .windows
            .entry(inst.clone())
            .or_insert_with(|| BreakoutWindow {
                highs: VecDeque::with_capacity(self.lookback),
                lows: VecDeque::with_capacity(self.lookback),
                extension: ExtensionState::new(),
            });
        let prices = high.to_f64().zip(low.to_f64()).zip(close.to_f64());
        let extension =
            prices.and_then(|((high, low), close)| win.extension.update(high, low, close));

        // Evaluate strictly against prior lookback bars before inserting the current bar.
        let (up, down) = if win.highs.len() == self.lookback {
            let Some(prior_high) = win.highs.iter().copied().max() else {
                return Vec::new();
            };
            let Some(prior_low) = win.lows.iter().copied().min() else {
                return Vec::new();
            };
            (close > prior_high, close < prior_low)
        } else {
            (false, false)
        };

        if win.highs.len() == self.lookback {
            win.highs.pop_front();
            win.lows.pop_front();
        }
        win.highs.push_back(high);
        win.lows.push_back(low);
        // Only the signal that opens a position is held back. The other one always closes it.
        let near = self.max_extension.is_none_or(|max| {
            extension.is_some_and(|atrs| match self.direction {
                Direction::Long => atrs <= max,
                Direction::Short => -atrs <= max,
            })
        });
        let (up, down) = match self.direction {
            Direction::Long => (up && near, down),
            Direction::Short => (up, down && near),
        };
        self.act(up, down, inst, ctx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::PortfolioLedger;
    use rust_decimal_macros::dec;
    use stockwise_bus::{EventPriority, MonotonicSeq, SimulatedClock};
    use stockwise_types::{Bar, Price};

    fn bar_event(inst: &InstrumentId, ts: i64, close: i64) -> EventEnvelope<MarketEvent> {
        let px = Price::try_new(Decimal::from(close)).unwrap();
        let bar = Bar {
            instrument: inst.clone(),
            open_ts_ns: ts,
            close_ts_ns: ts,
            open: px,
            high: px,
            low: px,
            close: px,
            volume: dec!(100),
        };
        EventEnvelope::new(
            MonotonicSeq(ts as u64),
            ts,
            EventPriority::Market,
            MarketEvent::Bar(bar),
        )
    }

    #[test]
    fn sma_cross_emits_buy_on_bullish_cross() {
        let inst: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let mut strat = SmaCrossStrategy::new("sma-test", 2, 4, Qty::new(dec!(5)));
        let clock = SimulatedClock::new(0);
        let ledger = PortfolioLedger::new();
        let prices = BTreeMap::new();
        let ctx = StrategyContext::new(&clock, &ledger, &prices);

        // Downtrend keeps fast below slow, then sharp rally triggers crossover.
        let series = [100, 99, 98, 97, 96, 110, 120];
        let mut intents = Vec::new();
        for (i, c) in series.iter().enumerate() {
            intents.extend(strat.on_event(&bar_event(&inst, i as i64 + 1, *c), &ctx));
        }
        assert_eq!(intents.len(), 1);
        match &intents[0] {
            OrderIntent::Submit { side, qty, .. } => {
                assert_eq!(*side, Side::Buy);
                assert_eq!(qty.as_decimal(), dec!(5));
            }
            other => panic!("unexpected intent: {other:?}"),
        }
    }

    #[test]
    fn rsi_reversion_buys_when_oversold() {
        let inst: InstrumentId = "BINANCE:BTCUSDT".parse().unwrap();
        let mut strat = RsiReversionStrategy::new("rsi-test", 3, 30.0, 70.0, Qty::new(dec!(1)));
        let clock = SimulatedClock::new(0);
        let ledger = PortfolioLedger::new();
        let prices = BTreeMap::new();
        let ctx = StrategyContext::new(&clock, &ledger, &prices);

        let mut buys = 0usize;
        for (i, c) in [100, 95, 90, 85, 80].iter().enumerate() {
            for intent in strat.on_event(&bar_event(&inst, i as i64 + 1, *c), &ctx) {
                if matches!(
                    intent,
                    OrderIntent::Submit {
                        side: Side::Buy,
                        ..
                    }
                ) {
                    buys += 1;
                }
            }
        }
        assert!(buys >= 1);
    }

    #[test]
    fn breakout_triggers_above_prior_window_high() {
        let inst: InstrumentId = "NSE:INFY".parse().unwrap();
        let mut strat = BreakoutStrategy::new("bo-test", 3, Qty::new(dec!(10)));
        let clock = SimulatedClock::new(0);
        let ledger = PortfolioLedger::new();
        let prices = BTreeMap::new();
        let ctx = StrategyContext::new(&clock, &ledger, &prices);

        let mut intents = Vec::new();
        for (i, c) in [100, 102, 101, 102, 105].iter().enumerate() {
            intents.extend(strat.on_event(&bar_event(&inst, i as i64 + 1, *c), &ctx));
        }
        assert_eq!(intents.len(), 1);
        assert!(matches!(
            intents[0],
            OrderIntent::Submit {
                side: Side::Buy,
                ..
            }
        ));
    }

    #[test]
    fn breakout_uses_exact_decimal_comparison() {
        let inst: InstrumentId = "BINANCE:BTCUSDT".parse().unwrap();
        let mut strat = BreakoutStrategy::new("bo-dec", 2, Qty::new(dec!(1)));
        let clock = SimulatedClock::new(0);
        let ledger = PortfolioLedger::new();
        let prices = BTreeMap::new();
        let ctx = StrategyContext::new(&clock, &ledger, &prices);

        let dec_bar = |ts: i64, raw: &str| {
            let px = Price::try_new(raw.parse::<Decimal>().unwrap()).unwrap();
            let bar = Bar {
                instrument: inst.clone(),
                open_ts_ns: ts,
                close_ts_ns: ts,
                open: px,
                high: px,
                low: px,
                close: px,
                volume: dec!(1),
            };
            EventEnvelope::new(
                MonotonicSeq(ts as u64),
                ts,
                EventPriority::Market,
                MarketEvent::Bar(bar),
            )
        };

        assert!(strat.on_event(&dec_bar(1, "100"), &ctx).is_empty());
        assert!(strat.on_event(&dec_bar(2, "100"), &ctx).is_empty());
        // 100.00000000000000001 rounds to 100.0 in f64 but is strictly > 100 in Decimal.
        let intents = strat.on_event(&dec_bar(3, "100.00000000000000001"), &ctx);
        assert_eq!(intents.len(), 1);
        assert!(matches!(
            intents[0],
            OrderIntent::Submit {
                side: Side::Buy,
                ..
            }
        ));
    }
}
