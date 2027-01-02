//! Write-once strategy contract shared by historical replay, paper trading, and live execution.

use crate::earnings::EarningsBlock;
use crate::error::EngineError;
use crate::ledger::PortfolioLedger;
use crate::loss_limit::LossLimit;
use crate::reason::Reasons;
use crate::rebalance::BasketChoice;
use crate::sim::OpenOrder;
use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
use serde_json::Value;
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

    pub(crate) const fn prices(&self) -> &BTreeMap<InstrumentId, Price> {
        self.last_prices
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

/// A rebalance of a basket that fell on a day on which it could not trade.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MissedRebalance {
    /// The day it was due, counted from 1970-01-01.
    pub day: i64,
    /// It was made on a later day. Otherwise it is still due.
    pub made_up: bool,
}

/// Read what a [`Strategy::save`] gave.
pub(crate) fn saved_state<T: DeserializeOwned>(saved: &Value) -> Result<T, EngineError> {
    T::deserialize(saved).map_err(|e| {
        EngineError::InvalidStrategySpec(format!("the saved state of the strategy: {e}"))
    })
}

/// Why a rule opens no position, as far as it is for a symbol that it only looks at, such as a market index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldOff {
    /// Each condition and whether it holds, such as "`close of ^NSEI > sma(200) of ^NSEI` does not hold".
    pub conditions: Vec<String>,
    /// Whether the rule would open a position without them.
    pub only: bool,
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

    /// Why the orders were sent that it gave since the start of the last [`Self::on_event`], those of
    /// [`Self::on_bars_end`] included. A wrapper has to pass them on.
    fn reasons(&self) -> Reasons {
        Reasons::new()
    }

    /// Called once all bars of one time were seen, the last of which ended at `now_ns`. Here a strategy can
    /// choose between its symbols, which [`Self::on_event`] shows one after the other. `waiting` are the orders
    /// that wait in the account now. After orders were answered it is called again, until it gives none: then it
    /// can put another one in the place of one that was refused. A wrapper has to pass it on.
    fn on_bars_end(
        &mut self,
        _now_ns: i64,
        _waiting: &[OpenOrder],
        _ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        Vec::new()
    }

    /// React to a sequenced execution event (ack, fill, cancel, reject).
    fn on_execution(&mut self, _env: &EventEnvelope<ExecutionEvent>, _ctx: &StrategyContext<'_>) {}

    /// The order `id` was not sent, because a person has to approve it first. [`Self::on_execution`] hears right
    /// after that it was refused, as nothing of it is in the account. `waits_as` is the order that an approval
    /// sends, under whose id its fill comes: this one, or an earlier one that this one only repeats. An id that
    /// the strategy never gave stands for an order it does not know. A wrapper has to pass it on.
    fn on_staged(&mut self, _id: &str, _waits_as: &str) {}

    /// Take in a finished bar of a symbol that the strategy looks at and does not trade, in the order
    /// of time. It counts for the events that end with it or later. Only `run` calls this: a backtest
    /// has all these bars from the start. A wrapper has to pass it on.
    fn on_reference(&mut self, _bar: &Bar) {}

    /// Called before the first event when the account's ledger keeps this strategy's orders as
    /// `<prefix>-<id>`, because others may use the same ids. A wrapper has to pass it on.
    fn set_order_prefix(&mut self, _prefix: &str) {}

    /// What the strategy remembers and cannot work out again from past bars and the account's fills, for
    /// [`Self::restore`]. `None` when there is nothing of the kind. A wrapper adds that of its strategy.
    fn save(&self) -> Option<Value> {
        None
    }

    /// Go on from what [`Self::save`] gave, after the bars up to then were shown again.
    fn restore(&mut self, _saved: &Value) -> Result<(), EngineError> {
        Ok(())
    }

    /// The last rebalance that could not be made on its day. A wrapper has to pass it on.
    fn missed_rebalance(&self) -> Option<MissedRebalance> {
        None
    }

    /// The choice of the last rebalance, once, when its file has `screen = true`. A wrapper has to pass it on.
    fn take_choice(&mut self) -> Option<BasketChoice> {
        None
    }

    /// Decide the day of the bar `newest`, and those after it, without waiting for `symbols`, which have no price yet.
    /// Only a basket with `screen = true` is told. A wrapper has to pass it on.
    fn leave_out(&mut self, _symbols: &[InstrumentId], _newest: &Bar) {}

    /// How much the strategy may lose since its best day before it buys no more. A wrapper has to pass it on.
    fn loss_limit(&self) -> Option<LossLimit> {
        None
    }

    /// How many more bars of `instrument` have to end until a signal to open a position in it counts, while
    /// the strategy waits after an exit. A wrapper has to pass it on.
    fn bars_to_wait(&self, _instrument: &InstrumentId) -> Option<usize> {
        None
    }

    /// The conditions on symbols that are only looked at which kept the strategy from opening a position in
    /// `instrument` on its last bar. A wrapper has to pass it on.
    fn held_off(&self, _instrument: &InstrumentId) -> Option<HeldOff> {
        None
    }

    /// Explicit refusal reason if a guardrail (such as `avoid_earnings_days`) suppressed an entry on
    /// `instrument`. A wrapper has to pass it on.
    fn blocked_reason(&self, _instrument: &InstrumentId) -> Option<String> {
        None
    }

    /// All entries suppressed by `avoid_earnings_days` during this run. A wrapper has to pass it on.
    fn earnings_blocks(&self) -> Vec<EarningsBlock> {
        Vec::new()
    }

    /// What the user should know after a run, such as signals that gave no order. Each problem is
    /// listed once.
    fn warnings(&self) -> Vec<String> {
        Vec::new()
    }

    /// Signals that gave no order because the file says so, counted for each reason. A test shows them beside the
    /// warnings. A wrapper adds that of its strategy.
    fn left_out(&self) -> Vec<String> {
        Vec::new()
    }

    /// Forget the warnings and the counts so far, such as those about bars before the first day.
    fn clear_warnings(&mut self) {}
}
