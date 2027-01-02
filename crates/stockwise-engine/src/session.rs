//! The one loop that runs a [`Strategy`]: every run mode feeds its events through [`step`].

use crate::error::EngineError;
use crate::fill::first_price_ts_ns;
use crate::ledger::PortfolioLedger;
use crate::sim::OpenOrder;
use crate::strategy::{Strategy, StrategyContext};
use std::collections::BTreeMap;
use stockwise_bus::{Clock, EventEnvelope, EventPriority, MonotonicSeq, SimulatedClock};
use stockwise_types::{ExecutionEvent, InstrumentId, MarketEvent, Money, OrderIntent, Price};

/// What [`step`] needs from the side that holds the orders and the money.
///
/// Implemented by [`crate::SimBroker`] (backtests) and [`crate::PaperBroker`] (paper trading).
/// Currency and costs of an order must come from the order's own instrument, which need not be
/// the instrument of the event the strategy reacted to.
pub trait Broker {
    /// Take in a price: end expired orders and fill the waiting ones it reaches.
    ///
    /// An error means nothing was changed, so the same event may be sent again.
    fn on_market(
        &mut self,
        event: &MarketEvent,
        now_ns: i64,
    ) -> Result<Vec<ExecutionEvent>, EngineError>;

    /// Place, cancel or amend an order decided on the event last given to [`Self::on_market`].
    fn submit(
        &mut self,
        intent: &OrderIntent,
        now_ns: i64,
    ) -> Result<Vec<ExecutionEvent>, EngineError>;

    /// After [`Self::submit`]: the order that waits for a person to approve it because of that intent, for
    /// [`Strategy::on_staged`].
    fn staged(&self) -> Option<&str> {
        None
    }

    /// Cash, positions and fills after the last call.
    fn ledger(&self) -> &PortfolioLedger;

    /// Latest price per instrument.
    fn last_prices(&self) -> &BTreeMap<InstrumentId, Price>;

    /// The orders that wait for a price now, for [`Strategy::on_bars_end`].
    fn waiting_orders(&self) -> Result<Vec<OpenOrder>, EngineError> {
        Ok(Vec::new())
    }
}

/// Run one market event through broker and strategy, and return every execution it caused.
///
/// Order of work: waiting orders meet the new price, the strategy hears about their fills, the
/// strategy sees the event, its orders are placed, and it hears the answers.
///
/// Time: a bar is acted on at its close time, whatever `clock` says. A live run that receives the
/// 15:00 bar two seconds late therefore still trades at the next bar's open, as a backtest does.
/// A quote is acted on at the `clock` time, or its own if that is later.
///
/// `seq` numbers the events the strategy sees. Start it at 0 and pass the same variable each time.
///
/// An error from [`crate::PaperBroker`] always comes before the strategy saw the event, so the
/// call can be repeated. With [`crate::SimBroker`] an error ends the backtest.
pub fn step(
    strategy: &mut dyn Strategy,
    broker: &mut dyn Broker,
    event: &MarketEvent,
    clock: &dyn Clock,
    seq: &mut u64,
) -> Result<Vec<ExecutionEvent>, EngineError> {
    let now_ns = match event {
        MarketEvent::Bar(bar) => bar.close_ts_ns,
        _ => clock.now_ns().max(event.ts_ns()),
    };
    let mut next_seq = || {
        let current = MonotonicSeq(*seq);
        *seq = seq.saturating_add(1);
        current
    };
    let mut executions = broker.on_market(event, now_ns)?;
    for exec in &executions {
        tell(strategy, broker, clock, next_seq(), now_ns, exec);
    }

    let env = EventEnvelope::new(
        next_seq(),
        event.ts_ns(),
        EventPriority::Market,
        event.clone(),
    );
    let ctx = StrategyContext::new(clock, broker.ledger(), broker.last_prices());
    let intents = strategy.on_event(&env, &ctx);

    let answered = executions.len();
    for intent in &intents {
        executions.extend(submit(strategy, broker, intent, now_ns)?);
    }
    for exec in &executions[answered..] {
        tell(strategy, broker, clock, next_seq(), now_ns, exec);
    }
    Ok(executions)
}

/// Place an order, and tell the strategy if it has to be approved first. The answers are still to be told.
fn submit(
    strategy: &mut dyn Strategy,
    broker: &mut dyn Broker,
    intent: &OrderIntent,
    now_ns: i64,
) -> Result<Vec<ExecutionEvent>, EngineError> {
    let answers = broker.submit(intent, now_ns)?;
    if let Some(waits_as) = broker.staged() {
        strategy.on_staged(intent.client_order_id(), waits_as);
    }
    Ok(answers)
}

/// Tell `strategy` of `executions` that no market event caused.
pub(crate) fn tell_all(
    strategy: &mut dyn Strategy,
    broker: &dyn Broker,
    clock: &dyn Clock,
    seq: &mut u64,
    (now_ns, executions): (i64, &[ExecutionEvent]),
) {
    for exec in executions {
        tell(strategy, broker, clock, MonotonicSeq(*seq), now_ns, exec);
        *seq = seq.saturating_add(1);
    }
}

/// For each of `events`, which are in the order of time, whether it is the last one of its time.
///
/// Bars that run side by side belong together, also when they end hours apart: a share whose bars end early,
/// as around a half day, is not alone with its signal then. They end together with the last of them. An order
/// for the first one still comes before its next open.
#[must_use]
pub fn ends_of_time<'a>(events: impl IntoIterator<Item = &'a MarketEvent>) -> Vec<bool> {
    let mut ends = Vec::new();
    let mut first_end_ns = None;
    for event in events {
        let later = |end_ns| first_price_ts_ns(event) >= end_ns && event.ts_ns() > end_ns;
        if first_end_ns.is_some_and(later) {
            first_end_ns = None;
            if let Some(last) = ends.last_mut() {
                *last = true;
            }
        }
        first_end_ns.get_or_insert(event.ts_ns());
        ends.push(false);
    }
    if let Some(last) = ends.last_mut() {
        *last = true;
    }
    ends
}

/// Tell the strategy that all bars of one time were seen, the last of which ended at `now_ns`, and place the
/// orders it chooses then. It is called after the last [`step`] of them, with the same `clock` and `seq`.
///
/// After an error the strategy has heard of every order that was placed, so nothing is lost.
pub fn end_bars(
    strategy: &mut dyn Strategy,
    broker: &mut dyn Broker,
    now_ns: i64,
    clock: &dyn Clock,
    seq: &mut u64,
) -> Result<Vec<ExecutionEvent>, EngineError> {
    let mut executions = Vec::new();
    loop {
        let waiting = broker.waiting_orders()?;
        let ctx = StrategyContext::new(clock, broker.ledger(), broker.last_prices());
        let intents = strategy.on_bars_end(now_ns, &waiting, &ctx);
        if intents.is_empty() {
            return Ok(executions);
        }
        for intent in &intents {
            for exec in submit(strategy, broker, intent, now_ns)? {
                let current = MonotonicSeq(*seq);
                *seq = seq.saturating_add(1);
                tell(strategy, broker, clock, current, now_ns, &exec);
                executions.push(exec);
            }
        }
    }
}

/// Knows prices and trades nothing.
#[derive(Default)]
struct NoOrders {
    ledger: PortfolioLedger,
    prices: BTreeMap<InstrumentId, Price>,
}

impl Broker for NoOrders {
    fn on_market(
        &mut self,
        event: &MarketEvent,
        _now_ns: i64,
    ) -> Result<Vec<ExecutionEvent>, EngineError> {
        if let MarketEvent::Bar(bar) = event {
            self.prices.insert(bar.instrument.clone(), bar.close);
        }
        Ok(Vec::new())
    }

    fn submit(
        &mut self,
        intent: &OrderIntent,
        _now_ns: i64,
    ) -> Result<Vec<ExecutionEvent>, EngineError> {
        Ok(vec![ExecutionEvent::Cancelled {
            client_order_id: intent.client_order_id().to_string(),
        }])
    }

    fn ledger(&self) -> &PortfolioLedger {
        &self.ledger
    }

    fn last_prices(&self) -> &BTreeMap<InstrumentId, Price> {
        &self.prices
    }
}

/// Show a strategy the `events` before its first day, so that its indicators are ready. Its orders
/// are cancelled. With `cash` it can size them as usual; a basket gets none, so that its first
/// rebalance is still due afterwards.
pub fn warm_up(
    strategy: &mut dyn Strategy,
    events: &[MarketEvent],
    cash: Option<Money>,
) -> Result<(), EngineError> {
    let mut broker = NoOrders::default();
    if let Some(cash) = cash {
        broker.ledger.deposit(cash)?;
    }
    let clock = SimulatedClock::new(events.first().map_or(0, MarketEvent::ts_ns));
    let mut seq = 0;
    for (event, last) in events.iter().zip(ends_of_time(events)) {
        clock.advance_to(event.ts_ns())?;
        step(strategy, &mut broker, event, &clock, &mut seq)?;
        if last {
            end_bars(strategy, &mut broker, event.ts_ns(), &clock, &mut seq)?;
        }
    }
    strategy.clear_warnings();
    Ok(())
}

fn tell(
    strategy: &mut dyn Strategy,
    broker: &dyn Broker,
    clock: &dyn Clock,
    seq: MonotonicSeq,
    now_ns: i64,
    exec: &ExecutionEvent,
) {
    let env = EventEnvelope::new(seq, now_ns, EventPriority::Execution, exec.clone());
    let ctx = StrategyContext::new(clock, broker.ledger(), broker.last_prices());
    strategy.on_execution(&env, &ctx);
}
