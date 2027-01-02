//! `max_drawdown_pct`: a strategy that has lost too much since its best day buys no more, and still sells.
//!
//! A backtest applies it in [`crate::run_replay`], and `run` with the pause of a strategy. Both look at the
//! money of the strategy when a bar has closed for all of its symbols, and both use [`BestDay`].

use crate::earnings::EarningsBlock;
use crate::error::EngineError;
use crate::reason::Reasons;
use crate::rebalance::BasketChoice;
use crate::replay::{ReplayConfig, ReplayResult, run_replay_after};
use crate::sim::OpenOrder;
use crate::strategy::{HeldOff, MissedRebalance, Strategy, StrategyContext};
use crate::toml_strategy::TomlStrategySpec;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::str::FromStr;
use stockwise_bus::EventEnvelope;
use stockwise_bus::hours::session_date;
use stockwise_types::{Bar, ExecutionEvent, InstrumentId, MarketEvent, OrderIntent};

/// Why a backtest refuses a purchase after the limit was reached.
pub const LOST_TOO_MUCH: &str =
    "the strategy has lost more than max_drawdown_pct since its best day";

/// The limit of a strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LossLimit {
    /// Percent of the highest value at a close.
    pub pct: Decimal,
    /// The strategy holds a basket: it does not rebalance any more, so its shares stay.
    pub basket: bool,
}

/// Read a `max_drawdown_pct`: an exact number above 0 and below 100.
pub fn parse_max_drawdown(raw: &str) -> Result<Decimal, EngineError> {
    let invalid = |why: String| {
        EngineError::InvalidStrategySpec(format!(
            "max_drawdown_pct must be a number such as \"15\", {why}"
        ))
    };
    let pct = Decimal::from_str(raw.trim()).map_err(|_| invalid(format!("got {raw:?}")))?;
    if pct <= Decimal::ZERO || pct >= Decimal::ONE_HUNDRED {
        return Err(invalid(format!("above 0 and below 100, got {pct}")));
    }
    Ok(pct)
}

/// The highest value of a strategy at a close, open positions at their price included.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BestDay {
    pub value: Decimal,
    pub at_ns: i64,
}

impl BestDay {
    /// Take in the `value` at a close. Returns by how many percent it is below the highest one.
    pub fn see(&mut self, value: Decimal, at_ns: i64) -> Decimal {
        if value >= self.value {
            *self = Self { value, at_ns };
            return Decimal::ZERO;
        }
        let lost = (self.value - value).checked_mul(Decimal::ONE_HUNDRED);
        // Without money at the start there is nothing to lose a share of.
        lost.and_then(|lost| lost.checked_div(self.value))
            .filter(|_| self.value > Decimal::ZERO)
            .unwrap_or_default()
    }
}

/// When a strategy stopped buying, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoppedBuying {
    /// The close at which the limit was reached.
    pub at_ns: i64,
    /// The close with the highest value.
    pub best_at_ns: i64,
    /// Percent below that value.
    pub lost_pct: Decimal,
    /// The limit.
    pub limit_pct: Decimal,
}

/// What the limit did in a backtest, beside the same test without it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LossLimitEffect {
    pub max_drawdown_pct: Decimal,
    /// The day of the close at which it was reached, `YYYY-MM-DD`. `None` when it was not.
    pub reached_on: Option<String>,
    /// The day of the highest value before that, and how many percent below it the strategy was.
    pub best_day: Option<String>,
    pub lost_pct: Option<Decimal>,
    pub without_limit: WithoutLimit,
    /// How to read it.
    pub note: &'static str,
}

/// The result of the same test without the limit.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WithoutLimit {
    pub total_return_pct: f64,
    pub max_drawdown_pct: f64,
    pub sharpe: Option<f64>,
    pub trades: usize,
}

/// Said with every limit, because it is tempting to choose the number that made the past look best.
pub const FITS_THE_PAST: &str = "A limit that helped in the past was not chosen for the future: do not pick the number that fits best.";

/// Test `spec` again without its limit, to show beside `result`. `None` when it has none.
pub fn loss_limit_effect(
    spec: &TomlStrategySpec,
    result: &ReplayResult,
    earlier: &[MarketEvent],
    events: &[MarketEvent],
    config: &ReplayConfig,
) -> Result<Option<LossLimitEffect>, EngineError> {
    let Some(limit) = spec.max_drawdown()? else {
        return Ok(None);
    };
    let free;
    // Without a stop the limit has changed nothing.
    let without = if result.stopped_buying.is_some() {
        let spec = TomlStrategySpec {
            max_drawdown_pct: None,
            ..spec.clone()
        };
        let mut strategy = spec.build_warm(earlier, config.initial_cash)?;
        free = run_replay_after(strategy.as_mut(), earlier, events, config)?;
        &free
    } else {
        result
    };
    let day = |ns| {
        let id = events.first().map(MarketEvent::instrument);
        id.map_or_else(String::new, |id| session_date(id, ns).to_string())
    };
    let stopped = result.stopped_buying;
    Ok(Some(LossLimitEffect {
        max_drawdown_pct: limit.normalize(),
        reached_on: stopped.map(|s| day(s.at_ns)),
        best_day: stopped.map(|s| day(s.best_at_ns)),
        lost_pct: stopped.map(|s| s.lost_pct),
        without_limit: WithoutLimit {
            total_return_pct: without.total_return_pct,
            max_drawdown_pct: without.max_drawdown_pct,
            sharpe: without.sharpe,
            trades: without.trades,
        },
        note: FITS_THE_PAST,
    }))
}

/// Watches the value of a strategy until its limit is reached.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Watch {
    pub(crate) limit: LossLimit,
    best: BestDay,
}

impl Watch {
    pub(crate) fn new(limit: LossLimit, value: Decimal, at_ns: i64) -> Self {
        let best = BestDay { value, at_ns };
        Self { limit, best }
    }

    /// Take in the value at a close.
    pub(crate) fn see(&mut self, value: Decimal, at_ns: i64) -> Option<StoppedBuying> {
        let lost = self.best.see(value, at_ns);
        (lost >= self.limit.pct).then(|| StoppedBuying {
            at_ns,
            best_at_ns: self.best.at_ns,
            lost_pct: lost.round_dp(2).normalize(),
            limit_pct: self.limit.pct.normalize(),
        })
    }
}

/// A strategy with a [`LossLimit`]. It only carries the limit: who runs the strategy applies it.
pub(crate) struct LossLimited {
    inner: Box<dyn Strategy>,
    limit: LossLimit,
}

impl LossLimited {
    pub(crate) fn new(inner: Box<dyn Strategy>, limit: LossLimit) -> Self {
        Self { inner, limit }
    }
}

impl Strategy for LossLimited {
    fn loss_limit(&self) -> Option<LossLimit> {
        Some(self.limit)
    }

    fn name(&self) -> &str {
        self.inner.name()
    }

    fn on_event(
        &mut self,
        env: &EventEnvelope<MarketEvent>,
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        self.inner.on_event(env, ctx)
    }

    fn reasons(&self) -> Reasons {
        self.inner.reasons()
    }

    fn on_bars_end(
        &mut self,
        now_ns: i64,
        waiting: &[OpenOrder],
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        self.inner.on_bars_end(now_ns, waiting, ctx)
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

    fn left_out(&self) -> Vec<String> {
        self.inner.left_out()
    }

    fn on_execution(&mut self, env: &EventEnvelope<ExecutionEvent>, ctx: &StrategyContext<'_>) {
        self.inner.on_execution(env, ctx);
    }

    fn take_choice(&mut self) -> Option<BasketChoice> {
        self.inner.take_choice()
    }

    fn leave_out(&mut self, symbols: &[InstrumentId], newest: &Bar) {
        self.inner.leave_out(symbols, newest);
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

    fn save(&self) -> Option<Value> {
        self.inner.save()
    }

    fn restore(&mut self, saved: &Value) -> Result<(), EngineError> {
        self.inner.restore(saved)
    }

    fn missed_rebalance(&self) -> Option<MissedRebalance> {
        self.inner.missed_rebalance()
    }

    fn warnings(&self) -> Vec<String> {
        self.inner.warnings()
    }

    fn clear_warnings(&mut self) {
        self.inner.clear_warnings();
    }
}
