//! Deterministic historical `ReplayBackplane` running the exact [`Strategy`] contract.

use crate::calendar::bars_per_year;
use crate::costs::CostModel;
use crate::dividends::{self, DividendPayment, DividendSet, closed_results};
use crate::error::EngineError;
use crate::ledger::PortfolioLedger;
use crate::loss_limit::{StoppedBuying, Watch};
use crate::periods::{coins_only, value_starts};
use crate::reason::Reason;
use crate::session::{end_bars, ends_of_time, step, tell_all};
use crate::short::{ShortSummary, why_no_short};
use crate::sim::{FillTiming, OpenOrder, OrderTerms, SimBroker};
use crate::stats::{deflated_sharpe, probabilistic_sharpe};
use crate::strategy::Strategy;
use crate::volume::{FillModel, VolumeEffects};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use stockwise_bus::{BusEvent, Clock, ReplayQueue, SimulatedClock};
use stockwise_types::{Bar, Currency, Fill, InstrumentId, MarketEvent, Money, RiskLimits};

/// Daily bars of a year. [`bars_per_year`] has the other sizes.
pub(crate) const TRADING_DAYS_PER_YEAR: f64 = 252.0;

/// Configuration for a deterministic historical replay simulation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplayConfig {
    /// Starting cash balance and settlement currency.
    pub initial_cash: Money,
    /// Exact `Decimal` brokerage, statutory charges, and slippage model.
    pub cost_model: CostModel,
    /// Pre-trade risk limits enforced identically to paper and live execution.
    pub risk_limits: RiskLimits,
    /// Whether short-selling is permitted.
    pub allow_short: bool,
    /// When orders decided on a finished bar fill.
    #[serde(default)]
    pub fill_timing: FillTiming,
    /// What the size of an order costs, and how much of it a bar fills. [`FillTiming::SameClose`]
    /// always uses [`FillModel::Fixed`].
    #[serde(default)]
    pub fill_model: FillModel,
    /// Dividends to pay on the positions held over their ex-dates.
    #[serde(default)]
    pub dividends: DividendSet,
}

/// Complete deterministic result of a historical replay run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplayResult {
    /// Strategy name.
    pub strategy: String,
    /// Starting cash balance.
    pub initial_cash: Money,
    /// Final mark-to-market equity in `initial_cash.currency`.
    pub final_equity: Decimal,
    /// Total percentage return over the replay window.
    pub total_return_pct: f64,
    /// Peak-to-trough maximum drawdown percentage (non-negative).
    pub max_drawdown_pct: f64,
    /// Annualized Sharpe ratio (risk-free 0, sample std dev).
    pub sharpe: Option<f64>,
    /// Annualized Sortino ratio (downside deviation below 0).
    pub sortino: Option<f64>,
    /// Probabilistic Sharpe Ratio (`P(SR > 0)`) from per-observation returns.
    pub psr: Option<f64>,
    /// Deflated Sharpe Ratio (`n_trials = 1` for a single replay run).
    pub dsr: Option<f64>,
    /// Number of position-reducing / closing orders, however many fills each took.
    pub trades: usize,
    /// Number of closing orders with strictly positive net realized P&L.
    pub winning_trades: usize,
    /// Win rate (`winning_trades / trades`), clamped to `[0.0, 1.0]`.
    pub win_rate: Option<f64>,
    /// Gross profit divided by gross loss across closing orders (`None` if zero losses).
    pub profit_factor: Option<f64>,
    /// Cumulative exact `Decimal` fees paid across all fills.
    pub total_fees: Decimal,
    /// `total_fees` by the name of the cost model that charged them. Empty when all instruments have the same one.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fees_by_model: BTreeMap<String, Decimal>,
    /// Ordered list of executed fills.
    pub fills: Vec<Fill>,
    /// Account value at each time, once every symbol's price of that time is in `(ts_ns, equity)`.
    pub equity_curve: Vec<(i64, Decimal)>,
    /// The times in `equity_curve` at which only coins had a new price, in a test that also has shares. They count
    /// for the drawdown, and are no periods of their own in [`Self::period_returns`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub coins_only: Vec<i64>,
    /// Orders still waiting for a price when the data ended.
    #[serde(default)]
    pub open_orders: Vec<OpenOrder>,
    /// How many orders, cancels and amends were refused, at once or when an order was due to fill.
    #[serde(default)]
    pub rejected_orders: usize,
    /// How often each rule refused one. The counts add up to `rejected_orders`.
    #[serde(default)]
    pub reject_reasons: BTreeMap<String, usize>,
    /// Dividends booked, in order. They are part of the equity and of the trades' results.
    #[serde(default)]
    pub dividend_payments: Vec<DividendPayment>,
    /// Cash from dividends, less what short positions paid.
    #[serde(default)]
    pub total_dividends: Decimal,
    /// How orders were priced and limited.
    #[serde(default)]
    pub fill_model: FillModel,
    /// What the volume of the bars did to the orders.
    #[serde(default)]
    pub volume: VolumeEffects,
    /// What selling short did. `None` for a strategy that does not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short: Option<ShortSummary>,
    /// Why each order that filled was sent, by its `client_order_id`.
    #[serde(default, skip)]
    pub reasons: BTreeMap<String, Reason>,
    /// The price at which orders filled.
    #[serde(default, skip)]
    pub fill_timing: FillTiming,
    /// When `max_drawdown_pct` ended the purchases, if it did. [`crate::LossLimitEffect`] is for readers.
    #[serde(skip)]
    pub stopped_buying: Option<StoppedBuying>,
}

/// Dividends and the cost of borrowed shares in the order they were booked, for [`dividends::closed_results`].
fn all_payments(
    dividends: &[DividendPayment],
    short: Option<&ShortSummary>,
) -> Vec<DividendPayment> {
    let borrowed = short.into_iter().flat_map(|short| &short.payments);
    let mut all: Vec<_> = dividends.iter().chain(borrowed).cloned().collect();
    all.sort_by_key(|payment| payment.fills_before);
    all
}

/// Closed trades, worked out from the fills and dividends.
#[derive(Default)]
struct TradeStats {
    trades: usize,
    winning_trades: usize,
    gross_profit: Decimal,
    gross_loss: Decimal,
    total_fees: Decimal,
}

fn trade_stats(
    fills: &[Fill],
    payments: &[DividendPayment],
    currency: Currency,
) -> Result<TradeStats, EngineError> {
    let mut stats = TradeStats::default();
    let results = closed_results(fills, payments, currency)?;
    // An order that needed several bars to close a position is one trade.
    let mut trades: BTreeMap<&str, Decimal> = BTreeMap::new();
    for (fill, realized) in fills.iter().zip(results) {
        stats.total_fees = stats
            .total_fees
            .checked_add(fill.fee.amount)
            .ok_or(EngineError::Overflow("total fees"))?;
        if let Some(realized) = realized {
            *trades.entry(&fill.venue_order_id).or_default() += realized;
        }
    }
    for realized in trades.into_values() {
        stats.trades += 1;
        if realized > Decimal::ZERO {
            stats.winning_trades += 1;
            stats.gross_profit += realized;
        } else {
            stats.gross_loss -= realized;
        }
    }
    Ok(stats)
}

/// Add the account's value after an event at `ts_ns`, in place of the one before unless it is `new`, as
/// [`value_starts`] says.
pub(crate) fn push_value(curve: &mut Vec<(i64, Decimal)>, new: bool, ts_ns: i64, value: Decimal) {
    match curve.last_mut() {
        Some(last) if !new => *last = (last.0.max(ts_ns), value),
        _ => curve.push((ts_ns, value)),
    }
}

/// The bars of `events` by the time their open counts. A bar does not open before the event of its
/// own instrument that precedes it, so one instrument alone is replayed bar by bar.
fn bar_opens(events: &[MarketEvent]) -> Vec<(i64, &Bar)> {
    let mut sorted: Vec<_> = events.iter().collect();
    sorted.sort_by_key(|event| event.ts_ns());
    let mut before: BTreeMap<&InstrumentId, i64> = BTreeMap::new();
    let mut opens = Vec::new();
    for event in sorted {
        let before = before.insert(event.instrument(), event.ts_ns());
        if let MarketEvent::Bar(bar) = event {
            let from = before.map_or(bar.open_ts_ns, |ts_ns| ts_ns.max(bar.open_ts_ns));
            if from < bar.close_ts_ns {
                opens.push((from, bar));
            }
        }
    }
    opens.sort_by_key(|(from, _)| *from);
    opens
}

/// Run a deterministic event-driven historical replay over `events`.
///
/// Orders fill at a bar's open, so bars open and close in the order of time: one that opens with
/// others is matched before any of them closes, and bars that close together all do so before the
/// strategy sees the first. Among bars with the same times the strategy sees them, and its orders
/// are placed, in the order of `events`. [`FillTiming::SameClose`] takes one bar after the other.
///
/// Orders are accepted, checked, matched and booked by [`SimBroker`], and each event goes through
/// [`step`], as in paper trading.
pub fn run_replay(
    strategy: &mut dyn Strategy,
    events: &[MarketEvent],
    cfg: &ReplayConfig,
) -> Result<ReplayResult, EngineError> {
    run_replay_after(strategy, &[], events, cfg)
}

/// [`run_replay`] that knows the bars before `events`. They are not traded, and only tell what volume
/// and what moves are usual when the first orders fill.
pub fn run_replay_after(
    strategy: &mut dyn Strategy,
    earlier: &[MarketEvent],
    events: &[MarketEvent],
    cfg: &ReplayConfig,
) -> Result<ReplayResult, EngineError> {
    let terms = OrderTerms::Fixed {
        currency: cfg.initial_cash.currency,
        cost_model: Box::new(cfg.cost_model.clone()),
    };
    run_replay_on(strategy, earlier, events, cfg, terms)
}

/// [`run_replay_after`] with `terms` in place of `cfg.cost_model`, so that instruments with different
/// costs share one cash balance. All of them must settle in the currency of `cfg.initial_cash`.
pub fn run_replay_on(
    strategy: &mut dyn Strategy,
    earlier: &[MarketEvent],
    events: &[MarketEvent],
    cfg: &ReplayConfig,
    terms: OrderTerms,
) -> Result<ReplayResult, EngineError> {
    let currency: Currency = cfg.initial_cash.currency;
    let mut ledger = PortfolioLedger::new();
    ledger.deposit(cfg.initial_cash)?;
    let fill_model = match cfg.fill_timing {
        FillTiming::NextOpen => cfg.fill_model,
        FillTiming::SameClose => FillModel::Fixed,
    };
    let mut broker = SimBroker::new(
        ledger,
        cfg.risk_limits,
        terms,
        cfg.fill_timing,
        cfg.allow_short,
    )?
    .with_dividends(cfg.dividends.payable())
    .with_fill_model(fill_model, earlier);
    if let Some(terms) = cfg.cost_model.short {
        let mut traded = events.iter().map(MarketEvent::instrument);
        if let Some(refused) = traded.find_map(why_no_short) {
            return Err(EngineError::InvalidStrategySpec(refused));
        }
        // It takes one share after the other, so the account's value at a close would mix two days.
        if cfg.fill_timing == FillTiming::SameClose {
            return Err(EngineError::InvalidStrategySpec(
                "a strategy with side = \"short\" cannot be tested with fills at the close of the signal \
                 (`--fill close`); leave that out"
                    .into(),
            ));
        }
        broker = broker.with_short_terms(terms);
    }

    let clock = SimulatedClock::new(events.iter().map(MarketEvent::ts_ns).min().unwrap_or(0));
    let mut queue = ReplayQueue::new();
    for event in events {
        queue.try_push(event.ts_ns(), BusEvent::Market(event.clone()))?;
    }
    let opens = match cfg.fill_timing {
        FillTiming::NextOpen => bar_opens(events),
        FillTiming::SameClose => Vec::new(),
    };
    let mut opens = &opens[..];
    let mut equity_curve: Vec<(i64, Decimal)> = Vec::with_capacity(events.len());
    let mut seq = 0;
    let (mut reasons, mut most_reasons) = (BTreeMap::new(), MOST_REASONS);
    let mut watch = strategy
        .loss_limit()
        .map(|limit| Watch::new(limit, cfg.initial_cash.amount, clock.now_ns()));
    let mut stopped_buying = None;
    let mut in_order: Vec<&MarketEvent> = events.iter().collect();
    in_order.sort_by_key(|event| event.ts_ns());
    let starts = value_starts(&in_order);
    let coins_only = coins_only(&in_order, &starts);
    let mut starts = starts.into_iter();
    let mut ends = ends_of_time(in_order).into_iter();
    while let Some(env) = queue.pop_next(&clock) {
        let last = ends.next() == Some(true);
        let new = starts.next() != Some(false);
        let BusEvent::Market(event) = env.payload else {
            continue;
        };
        // Every price of the last period is in. An order decided on it has not filled yet.
        if let Some(&(at_ns, value)) = equity_curve.last()
            && new
            && let Some(watching) = &mut watch
            && let Some(stopped) = watching.see(value, at_ns)
        {
            let ended = broker.stop_buying(watching.limit);
            tell_all(strategy, &broker, &clock, &mut seq, (at_ns, &ended));
            (stopped_buying, watch) = (Some(stopped), None);
        }
        while let Some(&(now, _)) = opens.first()
            && now < env.ts_ns
        {
            let (together, later) = opens.split_at(opens.partition_point(|(from, _)| *from <= now));
            broker.begin_bars(together.iter().map(|(_, bar)| *bar))?;
            opens = later;
        }
        step(strategy, &mut broker, &event, &clock, &mut seq)?;
        if last {
            end_bars(strategy, &mut broker, env.ts_ns, &clock, &mut seq)?;
        }
        reasons.extend(strategy.reasons());
        // A strategy can ask again on every bar for what is refused, so only what filled or waits is kept.
        if reasons.len() > most_reasons {
            keep_reasons(&mut reasons, &broker);
            most_reasons = MOST_REASONS.max(2 * reasons.len());
        }
        let equity = broker.ledger.equity(currency, &broker.last_prices)?;
        push_value(&mut equity_curve, new, event.ts_ns(), equity);
    }

    keep_reasons(&mut reasons, &broker);
    // The last period counts too.
    if let (Some(watching), Some(&(at_ns, value))) = (&mut watch, equity_curve.last())
        && let Some(stopped) = watching.see(value, at_ns)
    {
        let ended = broker.stop_buying(watching.limit);
        tell_all(strategy, &broker, &clock, &mut seq, (at_ns, &ended));
        stopped_buying = Some(stopped);
    }

    let open_orders = broker.open_orders();
    let reject_reasons = broker.rejections().clone();
    let volume = broker.volume_effects();
    let dividend_payments = broker.dividend_payments().to_vec();
    let short = broker.short_summary()?;
    let total_dividends = dividends::total(&dividend_payments)?;
    let fills = broker.ledger.fills;
    let TradeStats {
        trades,
        winning_trades,
        gross_profit,
        gross_loss,
        total_fees,
    } = trade_stats(
        &fills,
        &all_payments(&dividend_payments, short.as_ref()),
        currency,
    )?;

    let mut fees_by_model = BTreeMap::new();
    if !cfg.cost_model.others.is_empty() {
        for model in cfg.cost_model.each() {
            fees_by_model.insert(model.name.clone(), Decimal::ZERO);
        }
        for fill in &fills {
            let paid = fees_by_model.entry(cfg.cost_model.of(&fill.instrument).name);
            *paid.or_default() += fill.fee.amount;
        }
    }

    let final_equity = equity_curve
        .last()
        .map_or(cfg.initial_cash.amount, |(_, eq)| *eq);
    let total_return_pct = if cfg.initial_cash.amount > Decimal::ZERO {
        final_equity
            .checked_sub(cfg.initial_cash.amount)
            .and_then(|diff| diff.checked_div(cfg.initial_cash.amount))
            .and_then(|ratio| ratio.checked_mul(Decimal::ONE_HUNDRED))
            .and_then(|pct| pct.to_f64())
            .filter(|v| v.is_finite())
            .unwrap_or(0.0)
    } else {
        0.0
    };

    let max_drawdown_pct = compute_max_drawdown(cfg.initial_cash.amount, &equity_curve);
    let returns = period_returns(cfg.initial_cash.amount, &equity_curve, &coins_only);
    let (sharpe, sortino, psr, dsr) = compute_return_ratios(&returns, bars_per_year(events).sqrt());

    let win_rate = (trades > 0).then(|| (winning_trades as f64 / trades as f64).clamp(0.0, 1.0));
    let profit_factor = if gross_loss > Decimal::ZERO {
        let gp = gross_profit.to_f64().unwrap_or(0.0);
        let gl = gross_loss.to_f64().unwrap_or(0.0);
        (gl > 0.0 && gp.is_finite() && gl.is_finite()).then_some(gp / gl)
    } else {
        None
    };

    Ok(ReplayResult {
        strategy: strategy.name().to_string(),
        initial_cash: cfg.initial_cash,
        final_equity,
        total_return_pct,
        max_drawdown_pct,
        sharpe,
        sortino,
        psr,
        dsr,
        trades,
        winning_trades,
        win_rate,
        profit_factor,
        total_fees,
        fees_by_model,
        fills,
        equity_curve,
        coins_only,
        open_orders,
        rejected_orders: reject_reasons.values().sum(),
        reject_reasons,
        dividend_payments,
        total_dividends,
        fill_model,
        volume,
        short,
        reasons,
        fill_timing: cfg.fill_timing,
        stopped_buying,
    })
}

/// So many reasons are kept before those of refused orders are forgotten.
const MOST_REASONS: usize = 10_000;

/// Forget the reasons of orders that neither filled nor wait.
fn keep_reasons(reasons: &mut BTreeMap<String, Reason>, broker: &SimBroker) {
    let waiting = broker.open_orders();
    let filled = broker
        .ledger
        .fills
        .iter()
        .map(|f| f.client_order_id.as_str());
    let known: BTreeSet<&str> = filled
        .chain(waiting.iter().map(|o| o.client_order_id.as_str()))
        .collect();
    reasons.retain(|id, _| known.contains(id.as_str()));
}

/// One return per point of the equity curve, starting from `initial_cash`. The change up to a time in
/// `coins_only` counts in the return of the next point, or of the one before when none follows, so that all
/// returns together are that of the whole curve.
pub(crate) fn period_returns(
    initial_cash: Decimal,
    equity_curve: &[(i64, Decimal)],
    coins_only: &[i64],
) -> Vec<f64> {
    let mut values: Vec<Decimal> = Vec::with_capacity(equity_curve.len());
    let counted = equity_curve
        .iter()
        .filter(|(ts_ns, _)| coins_only.binary_search(ts_ns).is_err());
    values.extend(counted.map(|(_, equity)| *equity));
    if let (Some(end), Some((_, last))) = (values.last_mut(), equity_curve.last()) {
        *end = *last;
    }
    let mut prev = initial_cash;
    values
        .into_iter()
        .map(|equity| {
            let r = (prev > Decimal::ZERO)
                .then(|| equity.checked_sub(prev)?.checked_div(prev)?.to_f64())
                .flatten()
                .unwrap_or(0.0);
            prev = equity;
            r
        })
        .collect()
}

impl ReplayResult {
    /// Dividends and the cost of borrowed shares in the order they were booked.
    #[must_use]
    pub fn payments(&self) -> Vec<DividendPayment> {
        all_payments(&self.dividend_payments, self.short.as_ref())
    }

    /// Portfolio return at each timestamp (not each event), starting from the initial cash. The times in
    /// `coins_only` have none of their own.
    #[must_use]
    pub fn period_returns(&self) -> Vec<f64> {
        period_returns(
            self.initial_cash.amount,
            &self.equity_curve,
            &self.coins_only,
        )
    }
}

fn compute_max_drawdown(initial_cash: Decimal, equity_curve: &[(i64, Decimal)]) -> f64 {
    let mut peak = initial_cash
        .to_f64()
        .filter(|v| v.is_finite())
        .unwrap_or(0.0)
        .max(0.0);
    let mut max_dd = 0.0_f64;
    for &(_, eq_dec) in equity_curve {
        let eq = eq_dec.to_f64().unwrap_or(0.0);
        if !eq.is_finite() {
            continue;
        }
        peak = peak.max(eq);
        if peak > 0.0 {
            max_dd = max_dd.max(((peak - eq) / peak * 100.0).clamp(0.0, 100.0));
        }
    }
    max_dd
}

/// Per-period (not annualised) moments of a return series.
pub(crate) struct ReturnMoments {
    pub(crate) mean: f64,
    pub(crate) sharpe: f64,
    pub(crate) skew: f64,
    /// Raw Pearson kurtosis (normal = 3.0).
    pub(crate) kurt: f64,
}

/// Moments of `returns`, or `None` when there are under two values or no variation.
pub(crate) fn return_moments(returns: &[f64]) -> Option<ReturnMoments> {
    let n = returns.len();
    if n < 2 {
        return None;
    }
    let nf = n as f64;
    let mean = returns.iter().sum::<f64>() / nf;
    let var = returns.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / (nf - 1.0);
    if !var.is_finite() || var <= 0.0 {
        return None;
    }
    let pop_std = (returns.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / nf).sqrt();
    let (skew, kurt) = if pop_std > 0.0 && pop_std.is_finite() {
        let standardised = |p: i32| {
            returns
                .iter()
                .map(|r| ((r - mean) / pop_std).powi(p))
                .sum::<f64>()
                / nf
        };
        (standardised(3), standardised(4))
    } else {
        (0.0, 3.0)
    };
    Some(ReturnMoments {
        mean,
        sharpe: mean / var.sqrt(),
        skew,
        kurt,
    })
}

/// Sharpe and Sortino ratio, times `yearly`, then PSR and DSR.
fn compute_return_ratios(
    returns: &[f64],
    yearly: f64,
) -> (Option<f64>, Option<f64>, Option<f64>, Option<f64>) {
    let Some(ReturnMoments {
        mean,
        sharpe: per_period_sr,
        skew,
        kurt,
    }) = return_moments(returns)
    else {
        return (None, None, None, None);
    };
    let n = returns.len();
    let nf = n as f64;
    let sharpe = Some(per_period_sr * yearly);

    let downside_var = returns
        .iter()
        .map(|r| {
            let d = r.min(0.0);
            d * d
        })
        .sum::<f64>()
        / nf;
    let sortino = (downside_var.is_finite() && downside_var > 0.0)
        .then(|| (mean / downside_var.sqrt()) * yearly);

    let psr = probabilistic_sharpe(per_period_sr, 0.0, n, skew, kurt);
    let dsr = deflated_sharpe(per_period_sr, 0.0, 1, n, skew, kurt);
    (sharpe, sortino, psr, dsr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategies::SmaCrossStrategy;
    use crate::strategy::StrategyContext;
    use rust_decimal_macros::dec;
    use stockwise_bus::EventEnvelope;
    use stockwise_types::{
        Bar, ExecutionEvent, InstrumentId, OrderIntent, OrderType, Price, Qty, Side, TimeInForce,
    };

    fn make_bar(
        inst: &InstrumentId,
        ts: i64,
        open: i64,
        high: i64,
        low: i64,
        close: i64,
    ) -> MarketEvent {
        MarketEvent::Bar(Bar {
            instrument: inst.clone(),
            open_ts_ns: ts,
            close_ts_ns: ts,
            open: Price::try_new(Decimal::from(open)).unwrap(),
            high: Price::try_new(Decimal::from(high)).unwrap(),
            low: Price::try_new(Decimal::from(low)).unwrap(),
            close: Price::try_new(Decimal::from(close)).unwrap(),
            volume: dec!(1000),
        })
    }

    struct ScriptedStrategy {
        name: String,
        actions: Vec<(usize, OrderIntent)>,
        seen: usize,
        exec_count: usize,
    }

    impl Strategy for ScriptedStrategy {
        fn name(&self) -> &str {
            &self.name
        }

        fn on_event(
            &mut self,
            _env: &EventEnvelope<MarketEvent>,
            _ctx: &StrategyContext<'_>,
        ) -> Vec<OrderIntent> {
            let idx = self.seen;
            self.seen += 1;
            self.actions
                .iter()
                .filter(|(i, _)| *i == idx)
                .map(|(_, o)| o.clone())
                .collect()
        }

        fn on_execution(
            &mut self,
            _env: &EventEnvelope<ExecutionEvent>,
            _ctx: &StrategyContext<'_>,
        ) {
            self.exec_count += 1;
        }
    }

    fn base_cfg(allow_short: bool) -> ReplayConfig {
        ReplayConfig {
            initial_cash: Money::new(dec!(100000), Currency::USD),
            cost_model: CostModel::us_zero(),
            risk_limits: RiskLimits {
                max_order_notional: dec!(50000),
                max_position_weight_pct: dec!(50),
                max_daily_loss: dec!(10000),
                kill_switch_armed: false,
            },
            allow_short,
            fill_timing: FillTiming::default(),
            fill_model: FillModel::Fixed,
            dividends: Default::default(),
        }
    }

    #[test]
    fn replay_is_byte_for_byte_deterministic() {
        let inst: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let prices = [
            100, 99, 98, 97, 96, 95, 96, 98, 102, 106, 110, 112, 108, 104, 100, 96, 94, 98, 104,
            110,
        ];
        let events: Vec<MarketEvent> = prices
            .iter()
            .enumerate()
            .map(|(i, &p)| make_bar(&inst, (i as i64 + 1) * 1_000, p, p + 1, p - 1, p))
            .collect();
        let cfg = base_cfg(false);

        let mut s1 = SmaCrossStrategy::new("sma", 2, 4, Qty::new(dec!(10)));
        let mut s2 = SmaCrossStrategy::new("sma", 2, 4, Qty::new(dec!(10)));
        let r1 = run_replay(&mut s1, &events, &cfg).unwrap();
        let r2 = run_replay(&mut s2, &events, &cfg).unwrap();

        assert_eq!(
            serde_json::to_string(&r1).unwrap(),
            serde_json::to_string(&r2).unwrap()
        );
        assert_eq!(r1.equity_curve.len(), events.len());
    }

    #[test]
    fn replay_applies_slippage_fees_and_handles_shorting_toggle() {
        let inst: InstrumentId = "BINANCE:BTCUSDT".parse().unwrap();
        let events = vec![
            make_bar(&inst, 1_000, 100, 101, 99, 100),
            make_bar(&inst, 2_000, 110, 111, 109, 110),
            make_bar(&inst, 3_000, 120, 121, 119, 120),
        ];
        let sell_intent = OrderIntent::Submit {
            client_order_id: "s1".into(),
            instrument: inst.clone(),
            side: Side::Sell,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };
        let buy_intent = OrderIntent::Submit {
            client_order_id: "b1".into(),
            instrument: inst,
            side: Side::Buy,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };

        // allow_short = false rejects opening sell
        let mut no_short_cfg = base_cfg(false);
        no_short_cfg.cost_model = CostModel::crypto_bps(dec!(10));
        no_short_cfg.initial_cash = Money::new(dec!(100000), Currency::USDT);
        let mut s_blocked = ScriptedStrategy {
            name: "short-test".into(),
            actions: vec![(0, sell_intent.clone())],
            seen: 0,
            exec_count: 0,
        };
        let r_blocked = run_replay(&mut s_blocked, &events, &no_short_cfg).unwrap();
        assert!(r_blocked.fills.is_empty());
        assert_eq!(s_blocked.exec_count, 1);

        // allow_short = true fills short @ 110 * (1 - 0.001) = 109.89 and covers @ 120 * 1.001 = 120.12
        let mut short_cfg = no_short_cfg;
        short_cfg.allow_short = true;
        let mut s_short = ScriptedStrategy {
            name: "short-test".into(),
            actions: vec![(0, sell_intent), (1, buy_intent)],
            seen: 0,
            exec_count: 0,
        };
        let r_short = run_replay(&mut s_short, &events, &short_cfg).unwrap();
        assert_eq!(r_short.fills.len(), 2);
        assert_eq!(r_short.fills[0].fill_price.as_decimal(), dec!(109.89));
        assert_eq!(r_short.fills[1].fill_price.as_decimal(), dec!(120.12));
        assert!(r_short.total_fees > Decimal::ZERO);
        assert_eq!(r_short.trades, 1);
        assert_eq!(r_short.winning_trades, 0);
        assert!(r_short.final_equity < dec!(100000));
    }

    #[test]
    fn replay_matches_resting_limit_and_stop_orders() {
        let inst: InstrumentId = "ALPACA:NVDA".parse().unwrap();
        let events = vec![
            make_bar(&inst, 1_000, 100, 101, 99, 100),
            make_bar(&inst, 2_000, 98, 99, 94, 96), // touches buy limit @ 95
            make_bar(&inst, 3_000, 96, 106, 95, 105), // crosses sell stop @ 104? wait use sell limit @ 105
        ];
        let buy_lim = OrderIntent::Submit {
            client_order_id: "lim-buy".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Limit {
                price: Price::try_new(dec!(95)).unwrap(),
            },
            tif: TimeInForce::Gtc,
        };
        let sell_lim = OrderIntent::Submit {
            client_order_id: "lim-sell".into(),
            instrument: inst,
            side: Side::Sell,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Limit {
                price: Price::try_new(dec!(105)).unwrap(),
            },
            tif: TimeInForce::Gtc,
        };
        let mut cfg = base_cfg(false);
        cfg.cost_model = CostModel::none();
        let mut strat = ScriptedStrategy {
            name: "lim-test".into(),
            actions: vec![(0, buy_lim), (1, sell_lim)],
            seen: 0,
            exec_count: 0,
        };
        let res = run_replay(&mut strat, &events, &cfg).unwrap();
        assert_eq!(res.fills.len(), 2);
        assert_eq!(res.fills[0].fill_price.as_decimal(), dec!(95));
        assert_eq!(res.fills[1].fill_price.as_decimal(), dec!(105));
        assert_eq!(res.final_equity, dec!(100100));
        assert_eq!(res.trades, 1);
        assert_eq!(res.winning_trades, 1);
        assert_eq!(res.win_rate, Some(1.0));
    }

    #[test]
    fn replay_triggers_resting_stop_orders_with_adverse_slippage() {
        let inst: InstrumentId = "ALPACA:NVDA".parse().unwrap();
        let events = vec![
            make_bar(&inst, 1_000, 100, 101, 99, 100),
            make_bar(&inst, 2_000, 100, 106, 99, 105), // crosses buy stop @ 104
            make_bar(&inst, 3_000, 103, 104, 96, 97),  // crosses sell stop @ 98
        ];
        let buy_stop = OrderIntent::Submit {
            client_order_id: "stp-buy".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Stop {
                trigger: Price::try_new(dec!(104)).unwrap(),
            },
            tif: TimeInForce::Gtc,
        };
        let sell_stop = OrderIntent::Submit {
            client_order_id: "stp-sell".into(),
            instrument: inst,
            side: Side::Sell,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Stop {
                trigger: Price::try_new(dec!(98)).unwrap(),
            },
            tif: TimeInForce::Gtc,
        };
        let mut cfg = base_cfg(false);
        cfg.cost_model = CostModel::us_zero(); // 5 bps adverse slippage
        let mut strat = ScriptedStrategy {
            name: "stop-test".into(),
            actions: vec![(0, buy_stop), (1, sell_stop)],
            seen: 0,
            exec_count: 0,
        };
        let res = run_replay(&mut strat, &events, &cfg).unwrap();
        assert_eq!(res.fills.len(), 2);
        // Buy stop triggers at max(104, open=100) = 104 * 1.0005 = 104.052
        assert_eq!(res.fills[0].fill_price.as_decimal(), dec!(104.052));
        // Sell stop triggers at min(98, open=103) = 98 * 0.9995 = 97.951
        assert_eq!(res.fills[1].fill_price.as_decimal(), dec!(97.951));
        assert_eq!(res.trades, 1);
        assert_eq!(res.winning_trades, 0);
        assert!(res.max_drawdown_pct > 0.0);
    }

    #[test]
    fn replay_resets_daily_pnl_on_utc_day_rollover() {
        let inst: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let day0 = 10 * 86_400 * 1_000_000_000_i64;
        let day1 = 11 * 86_400 * 1_000_000_000_i64;
        let events = vec![
            make_bar(&inst, day0 + 1_000, 100, 101, 99, 100),
            make_bar(&inst, day0 + 2_000, 100, 101, 99, 100), // bought at the open
            // Sold at the open: loss = -200 breaches max_daily_loss=100. Same UTC day -> blocked.
            make_bar(&inst, day0 + 3_000, 80, 81, 79, 80),
            make_bar(&inst, day1 + 1_000, 80, 81, 79, 80), // next UTC day -> allowed
            make_bar(&inst, day1 + 2_000, 80, 81, 79, 80),
        ];
        let mut cfg = base_cfg(false);
        cfg.cost_model = CostModel::none();
        cfg.risk_limits.max_daily_loss = dec!(100);
        let mk = |cid: &str, side: Side| OrderIntent::Submit {
            client_order_id: cid.into(),
            instrument: inst.clone(),
            side,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };
        let mut strat = ScriptedStrategy {
            name: "rollover-test".into(),
            actions: vec![
                (0, mk("b0", Side::Buy)),
                (1, mk("s1", Side::Sell)),
                (2, mk("b2-blocked", Side::Buy)),
                (3, mk("b3-allowed", Side::Buy)),
            ],
            seen: 0,
            exec_count: 0,
        };
        let res = run_replay(&mut strat, &events, &cfg).unwrap();
        let ids: Vec<&str> = res
            .fills
            .iter()
            .map(|f| f.client_order_id.as_str())
            .collect();
        assert_eq!(ids, vec!["b0", "s1", "b3-allowed"]);
    }

    #[test]
    fn replay_enforces_ioc_and_fok_on_book_snapshots() {
        use stockwise_types::{BookLevel, OrderBookL2};
        let inst: InstrumentId = "BINANCE:BTCUSDT".parse().unwrap();
        let book = MarketEvent::BookSnapshot(OrderBookL2 {
            instrument: inst.clone(),
            ts_ns: 1_000,
            bids: vec![BookLevel {
                price: Price::try_new(dec!(99)).unwrap(),
                qty: Qty::new(dec!(10)),
            }],
            asks: vec![BookLevel {
                price: Price::try_new(dec!(100)).unwrap(),
                qty: Qty::new(dec!(4)),
            }],
        });
        let events = vec![book];
        let mut cfg = base_cfg(false);
        cfg.cost_model = CostModel::none();
        cfg.initial_cash = Money::new(dec!(100000), Currency::USDT);

        // FOK requesting 10 when only 4 available must NOT fill or rest.
        let fok = OrderIntent::Submit {
            client_order_id: "fok-1".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Limit {
                price: Price::try_new(dec!(100)).unwrap(),
            },
            tif: TimeInForce::Fok,
        };
        let mut s_fok = ScriptedStrategy {
            name: "fok-test".into(),
            actions: vec![(0, fok)],
            seen: 0,
            exec_count: 0,
        };
        let r_fok = run_replay(&mut s_fok, &events, &cfg).unwrap();
        assert!(r_fok.fills.is_empty());
        assert_eq!(s_fok.exec_count, 1);

        // IOC requesting 10 when only 4 available fills 4 and cancels remainder (2 exec events).
        let ioc = OrderIntent::Submit {
            client_order_id: "ioc-1".into(),
            instrument: inst,
            side: Side::Buy,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Limit {
                price: Price::try_new(dec!(100)).unwrap(),
            },
            tif: TimeInForce::Ioc,
        };
        let mut s_ioc = ScriptedStrategy {
            name: "ioc-test".into(),
            actions: vec![(0, ioc)],
            seen: 0,
            exec_count: 0,
        };
        let r_ioc = run_replay(&mut s_ioc, &events, &cfg).unwrap();
        assert_eq!(r_ioc.fills.len(), 1);
        assert_eq!(r_ioc.fills[0].fill_qty.as_decimal(), dec!(4));
        assert_eq!(s_ioc.exec_count, 2);
    }

    #[test]
    fn replay_counts_resting_orders_in_weight_checks_and_uses_initial_cash_baseline() {
        let inst: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let events = vec![
            make_bar(&inst, 1_000, 100, 101, 99, 100),
            make_bar(&inst, 2_000, 100, 101, 99, 100),
        ];
        let mut cfg = base_cfg(false);
        cfg.cost_model = CostModel::none();
        // Equity = 100,000, weight limit = 50% (50,000).
        // Two resting buy limits of 300 @ 100 = 30,000 each -> second would push projected to 60,000 (60% > 50%).
        let lim1 = OrderIntent::Submit {
            client_order_id: "r1".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(300)),
            order_type: OrderType::Limit {
                price: Price::try_new(dec!(95)).unwrap(),
            },
            tif: TimeInForce::Gtc,
        };
        let lim2 = OrderIntent::Submit {
            client_order_id: "r2".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(300)),
            order_type: OrderType::Limit {
                price: Price::try_new(dec!(95)).unwrap(),
            },
            tif: TimeInForce::Gtc,
        };
        let mut exec_events = Vec::new();
        struct CaptureStrategy {
            actions: Vec<(usize, OrderIntent)>,
            seen: usize,
            execs: Vec<ExecutionEvent>,
        }
        impl Strategy for CaptureStrategy {
            fn name(&self) -> &str {
                "capture"
            }
            fn on_event(
                &mut self,
                _env: &EventEnvelope<MarketEvent>,
                _ctx: &StrategyContext<'_>,
            ) -> Vec<OrderIntent> {
                let idx = self.seen;
                self.seen += 1;
                self.actions
                    .iter()
                    .filter(|(i, _)| *i == idx)
                    .map(|(_, o)| o.clone())
                    .collect()
            }
            fn on_execution(
                &mut self,
                env: &EventEnvelope<ExecutionEvent>,
                _ctx: &StrategyContext<'_>,
            ) {
                self.execs.push(env.payload.clone());
            }
        }
        let mut cap = CaptureStrategy {
            actions: vec![(0, lim1), (1, lim2)],
            seen: 0,
            execs: Vec::new(),
        };
        let _ = run_replay(&mut cap, &events, &cfg).unwrap();
        exec_events.extend(cap.execs);
        assert!(matches!(exec_events[0], ExecutionEvent::Accepted { .. }));
        assert!(matches!(exec_events[1], ExecutionEvent::Rejected { .. }));

        // Initial cash baseline included in drawdown and returns:
        // Start 100,000, drop immediately to 90,000 on bar 0 -> max_drawdown_pct = 10.0%, 2 returns.
        let curve = [(1_000, dec!(90000)), (2_000, dec!(90000))];
        let dd = compute_max_drawdown(dec!(100000), &curve);
        let rets = period_returns(dec!(100000), &curve, &[]);
        assert!((dd - 10.0).abs() < 1e-9);
        assert_eq!(rets.len(), 2);
        assert!((rets[0] - (-0.1)).abs() < 1e-9);
        assert!((rets[1] - 0.0).abs() < 1e-9);

        // Decimal precision preserved for total_return_pct:
        // At 1e18, f64 loses +100 completely, so run_replay must subtract in Decimal first.
        let huge = Decimal::from(1_000_000_000_000_000_000_i64);
        let mut huge_cfg = base_cfg(false);
        huge_cfg.initial_cash = Money::new(huge, Currency::USD);
        huge_cfg.cost_model = CostModel::none();
        huge_cfg.risk_limits.max_order_notional = huge;
        let huge_events = vec![
            make_bar(&inst, 1_000, 100, 101, 99, 100),
            make_bar(&inst, 2_000, 200, 201, 199, 200),
            make_bar(&inst, 3_000, 300, 301, 299, 300),
        ];
        let mut huge_strat = ScriptedStrategy {
            name: "huge-dec".into(),
            actions: vec![
                (
                    0,
                    OrderIntent::Submit {
                        client_order_id: "h-buy".into(),
                        instrument: inst.clone(),
                        side: Side::Buy,
                        qty: Qty::new(dec!(1)),
                        order_type: OrderType::Market,
                        tif: TimeInForce::Ioc,
                    },
                ),
                (
                    1,
                    OrderIntent::Submit {
                        client_order_id: "h-sell".into(),
                        instrument: inst,
                        side: Side::Sell,
                        qty: Qty::new(dec!(1)),
                        order_type: OrderType::Market,
                        tif: TimeInForce::Ioc,
                    },
                ),
            ],
            seen: 0,
            exec_count: 0,
        };
        let huge_res = run_replay(&mut huge_strat, &huge_events, &huge_cfg).unwrap();
        assert_eq!(huge_res.final_equity, huge + dec!(100));
        assert!(huge_res.total_return_pct > 0.0);
        assert!((huge_res.total_return_pct - 1e-14).abs() < 1e-20);
    }

    #[test]
    fn replay_consumes_book_depth_across_immediate_orders_on_same_snapshot() {
        use stockwise_types::{BookLevel, OrderBookL2};
        let inst: InstrumentId = "BINANCE:BTCUSDT".parse().unwrap();
        let book = MarketEvent::BookSnapshot(OrderBookL2 {
            instrument: inst.clone(),
            ts_ns: 1_000,
            bids: vec![BookLevel {
                price: Price::try_new(dec!(99)).unwrap(),
                qty: Qty::new(dec!(10)),
            }],
            asks: vec![BookLevel {
                price: Price::try_new(dec!(100)).unwrap(),
                qty: Qty::new(dec!(4)),
            }],
        });
        let mut cfg = base_cfg(false);
        cfg.cost_model = CostModel::none();
        cfg.initial_cash = Money::new(dec!(100000), Currency::USDT);

        // Two FOK buys for 4 shares each on a 4-share ask level: only the first may fill.
        // A failed FOK for 10 emitted before them must NOT consume any liquidity.
        let fok_too_big = OrderIntent::Submit {
            client_order_id: "fok-big".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Limit {
                price: Price::try_new(dec!(100)).unwrap(),
            },
            tif: TimeInForce::Fok,
        };
        let fok_1 = OrderIntent::Submit {
            client_order_id: "fok-1".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(4)),
            order_type: OrderType::Limit {
                price: Price::try_new(dec!(100)).unwrap(),
            },
            tif: TimeInForce::Fok,
        };
        let fok_2 = OrderIntent::Submit {
            client_order_id: "fok-2".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(4)),
            order_type: OrderType::Limit {
                price: Price::try_new(dec!(100)).unwrap(),
            },
            tif: TimeInForce::Fok,
        };
        let mut s_fok = ScriptedStrategy {
            name: "fok-depth".into(),
            actions: vec![(0, fok_too_big), (0, fok_1), (0, fok_2)],
            seen: 0,
            exec_count: 0,
        };
        let r_fok = run_replay(&mut s_fok, std::slice::from_ref(&book), &cfg).unwrap();
        assert_eq!(r_fok.fills.len(), 1);
        assert_eq!(r_fok.fills[0].client_order_id, "fok-1");
        assert_eq!(r_fok.fills[0].fill_qty.as_decimal(), dec!(4));

        // A Market buy for 2 followed by a FOK buy for 4 must only fill the Market buy (leaving 2).
        let mkt_2 = OrderIntent::Submit {
            client_order_id: "mkt-2".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(2)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };
        let fok_4 = OrderIntent::Submit {
            client_order_id: "fok-4".into(),
            instrument: inst,
            side: Side::Buy,
            qty: Qty::new(dec!(4)),
            order_type: OrderType::Limit {
                price: Price::try_new(dec!(100)).unwrap(),
            },
            tif: TimeInForce::Fok,
        };
        let mut s_mix = ScriptedStrategy {
            name: "mkt-depth".into(),
            actions: vec![(0, mkt_2), (0, fok_4)],
            seen: 0,
            exec_count: 0,
        };
        let r_mix = run_replay(&mut s_mix, &[book], &cfg).unwrap();
        assert_eq!(r_mix.fills.len(), 1);
        assert_eq!(r_mix.fills[0].client_order_id, "mkt-2");
        assert_eq!(r_mix.fills[0].fill_qty.as_decimal(), dec!(2));
    }

    #[test]
    fn replay_matches_cross_instrument_immediate_order_against_own_last_price() {
        let aapl: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let msft: InstrumentId = "ALPACA:MSFT".parse().unwrap();
        // MSFT trades at 500, then AAPL trades at 100.
        let events = vec![
            make_bar(&msft, 1_000, 500, 505, 495, 500),
            make_bar(&aapl, 2_000, 100, 101, 99, 100),
        ];
        let mut cfg = base_cfg(false);
        cfg.cost_model = CostModel::none();
        cfg.risk_limits.max_order_notional = dec!(50000);
        cfg.fill_timing = FillTiming::SameClose;

        // During AAPL's bar @ 100 (idx 1):
        // - IOC Buy MSFT @ 150 must NOT fill against AAPL's 100 bar (MSFT's last price is 500).
        // - IOC Buy MSFT @ 510 MUST fill against MSFT's last price (500), not AAPL's 100.
        let msft_miss = OrderIntent::Submit {
            client_order_id: "msft-miss".into(),
            instrument: msft.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(1)),
            order_type: OrderType::Limit {
                price: Price::try_new(dec!(150)).unwrap(),
            },
            tif: TimeInForce::Ioc,
        };
        let msft_hit = OrderIntent::Submit {
            client_order_id: "msft-hit".into(),
            instrument: msft,
            side: Side::Buy,
            qty: Qty::new(dec!(1)),
            order_type: OrderType::Limit {
                price: Price::try_new(dec!(510)).unwrap(),
            },
            tif: TimeInForce::Ioc,
        };
        let mut strat = ScriptedStrategy {
            name: "cross-inst-ioc".into(),
            actions: vec![(1, msft_miss), (1, msft_hit)],
            seen: 0,
            exec_count: 0,
        };
        let res = run_replay(&mut strat, &events, &cfg).unwrap();
        assert_eq!(res.fills.len(), 1);
        assert_eq!(res.fills[0].client_order_id, "msft-hit");
        assert_eq!(res.fills[0].fill_price, Price::try_new(dec!(500)).unwrap());
    }

    #[test]
    fn replay_amend_stop_with_new_limit_preserves_trigger_as_stop_limit() {
        let inst: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        // Bar 0: price 100 (submits Buy Stop @ 105).
        // Bar 1: price 100 (amends with new_limit = 104 -> StopLimit { trigger: 105, limit: 104 }).
        //        If trigger were dropped and it became Limit @ 104, bar 2 (high=103, low=99) would fill it!
        // Bar 2: high=103, low=99 (below trigger 105) -> must NOT fill.
        // Bar 3: high=106, low=102 (triggers 105, fills at <=104).
        let events = vec![
            make_bar(&inst, 1_000, 100, 101, 99, 100),
            make_bar(&inst, 2_000, 100, 101, 99, 100),
            make_bar(&inst, 3_000, 100, 103, 99, 102),
            make_bar(&inst, 4_000, 102, 106, 102, 103),
        ];
        let mut cfg = base_cfg(false);
        cfg.cost_model = CostModel::none();
        let submit = OrderIntent::Submit {
            client_order_id: "stop-amend-r1".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(1)),
            order_type: OrderType::Stop {
                trigger: Price::try_new(dec!(105)).unwrap(),
            },
            tif: TimeInForce::Day,
        };
        let amend = OrderIntent::Amend {
            client_order_id: "stop-amend-r1".into(),
            instrument: inst,
            new_qty: None,
            new_limit: Some(Price::try_new(dec!(104)).unwrap()),
        };
        let mut strat = ScriptedStrategy {
            name: "stop-amend-replay".into(),
            actions: vec![(0, submit), (1, amend)],
            seen: 0,
            exec_count: 0,
        };
        let res = run_replay(&mut strat, &events, &cfg).unwrap();
        assert_eq!(res.fills.len(), 1);
        assert_eq!(res.fills[0].client_order_id, "stop-amend-r1");
        assert_eq!(res.fills[0].ts_ns, 4_000);
        assert!(res.fills[0].fill_price.as_decimal() <= dec!(104));
    }

    #[test]
    fn replay_rejects_market_book_sweep_exceeding_max_order_notional_and_preserves_depth() {
        use stockwise_types::{BookLevel, OrderBookL2};
        let inst: InstrumentId = "BINANCE:BTCUSDT".parse().unwrap();
        let book = OrderBookL2 {
            instrument: inst.clone(),
            ts_ns: 1_000,
            bids: vec![BookLevel {
                price: Price::try_new(dec!(99)).unwrap(),
                qty: Qty::new(dec!(10)),
            }],
            asks: vec![
                BookLevel {
                    price: Price::try_new(dec!(101)).unwrap(),
                    qty: Qty::new(dec!(1)),
                },
                BookLevel {
                    price: Price::try_new(dec!(1000)).unwrap(),
                    qty: Qty::new(dec!(4)),
                },
            ],
        };
        let events = vec![MarketEvent::BookSnapshot(book)];
        let mut cfg = base_cfg(false);
        cfg.cost_model = CostModel::none();
        cfg.risk_limits.max_order_notional = dec!(500);
        // Order 1 sweeps 5 shares (1@101 + 4@1000 = 4101 > 500) -> MUST reject without consuming depth.
        let sweep = OrderIntent::Submit {
            client_order_id: "sweep-too-big".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(5)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };
        // Order 2 buys 1 share @ 101 (<= 500) -> MUST still find the 1@101 level intact!
        let small = OrderIntent::Submit {
            client_order_id: "small-ok".into(),
            instrument: inst,
            side: Side::Buy,
            qty: Qty::new(dec!(1)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };
        let mut strat = ScriptedStrategy {
            name: "book-notional-guard".into(),
            actions: vec![(0, sweep), (0, small)],
            seen: 0,
            exec_count: 0,
        };
        let res = run_replay(&mut strat, &events, &cfg).unwrap();
        assert_eq!(res.fills.len(), 1);
        assert_eq!(res.fills[0].client_order_id, "small-ok");
        assert_eq!(res.fills[0].fill_price, Price::try_new(dec!(101)).unwrap());
    }
}
