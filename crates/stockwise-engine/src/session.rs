//! The one loop that runs a [`Strategy`]: every run mode feeds its events through [`step`].

use crate::error::EngineError;
use crate::ledger::PortfolioLedger;
use crate::strategy::{Strategy, StrategyContext};
use std::collections::BTreeMap;
use stockwise_bus::{Clock, EventEnvelope, EventPriority, MonotonicSeq};
use stockwise_types::{ExecutionEvent, InstrumentId, MarketEvent, OrderIntent, Price};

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

    /// Cash, positions and fills after the last call.
    fn ledger(&self) -> &PortfolioLedger;

    /// Latest price per instrument.
    fn last_prices(&self) -> &BTreeMap<InstrumentId, Price>;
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
        executions.extend(broker.submit(intent, now_ns)?);
    }
    for exec in &executions[answered..] {
        tell(strategy, broker, clock, next_seq(), now_ns, exec);
    }
    Ok(executions)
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
