//! Write-once strategy contract shared by historical replay, paper trading, and live execution.

use crate::error::EngineError;
use crate::ledger::PortfolioLedger;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use stockwise_bus::{Clock, EventEnvelope};
use stockwise_types::{
    Bar, Currency, ExecutionEvent, InstrumentId, MarketEvent, OrderIntent, Price,
};

/// Read-only execution context provided to a [`Strategy`] on every event callback.
pub struct StrategyContext<'a> {
    /// Deterministic simulation or live wall clock.
    pub clock: &'a dyn Clock,
    /// Current multi-currency portfolio ledger snapshot.
    pub ledger: &'a PortfolioLedger,
    last_prices: &'a BTreeMap<InstrumentId, Price>,
}

impl<'a> StrategyContext<'a> {
    /// Construct a new [`StrategyContext`].
    #[must_use]
    pub const fn new(
        clock: &'a dyn Clock,
        ledger: &'a PortfolioLedger,
        last_prices: &'a BTreeMap<InstrumentId, Price>,
    ) -> Self {
        Self {
            clock,
            ledger,
            last_prices,
        }
    }

    /// Return the latest observed price for `inst`, if any market event has been seen.
    #[must_use]
    pub fn last_price(&self, inst: &InstrumentId) -> Option<Price> {
        self.last_prices.get(inst).copied()
    }

    /// Cash plus open positions at their last prices, in `currency`.
    pub fn equity(&self, currency: Currency) -> Result<Decimal, EngineError> {
        self.ledger.equity(currency, self.last_prices)
    }

    /// Currency `inst` trades in: what is held of it knows; otherwise go by the listing, then by what
    /// it was last held in, then by the account's only currency.
    #[must_use]
    pub fn currency_of(&self, inst: &InstrumentId) -> Currency {
        let position = self.ledger.position(inst);
        if let Some(held) = position.filter(|p| !p.net_qty().is_zero()) {
            return held.currency;
        }
        // The name of a price says what the feed quotes it in, one typed by a user does not.
        let priced = self.last_prices.get_key_value(inst);
        let inst = priced.map_or(inst, |(priced, _)| priced);
        let cash = self.ledger.cash.keys().collect::<Vec<_>>();
        inst.infer_currency(match (position, &cash[..]) {
            (Some(before), _) => before.currency,
            (None, [only]) => **only,
            _ => Currency::USD,
        })
    }
}

/// Deterministic trading strategy consuming sequenced market and execution events.
///
/// The exact same implementation runs unchanged in `ReplayBackplane`, `PaperBackplane`,
/// and `LiveBackplane`.
pub trait Strategy: Send {
    /// Stable strategy identifier used for telemetry, reports, and client order ID prefixes.
    fn name(&self) -> &str;

    /// React to a sequenced market event and optionally emit [`OrderIntent`] instructions.
    fn on_event(
        &mut self,
        env: &EventEnvelope<MarketEvent>,
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent>;

    /// React to a sequenced execution event (ack, fill, cancel, reject).
    fn on_execution(&mut self, _env: &EventEnvelope<ExecutionEvent>, _ctx: &StrategyContext<'_>) {}

    /// Take in a finished bar of a symbol that the strategy looks at and does not trade, in the order
    /// of time. It counts for the events that end with it or later. Only `run` calls this: a backtest
    /// has all these bars from the start. A wrapper has to pass it on.
    fn on_reference(&mut self, _bar: &Bar) {}

    /// Called before the first event when the account's ledger keeps this strategy's orders as
    /// `<prefix>-<id>`, because others may use the same ids. A wrapper has to pass it on.
    fn set_order_prefix(&mut self, _prefix: &str) {}

    /// What the user should know after a run, such as signals that gave no order. Each problem is
    /// listed once.
    fn warnings(&self) -> Vec<String> {
        Vec::new()
    }

    /// Forget the warnings so far, such as those about bars before the first day.
    fn clear_warnings(&mut self) {}
}
