//! Deterministic historical `ReplayBackplane` running the exact [`Strategy`] contract.

use crate::costs::CostModel;
use crate::error::{EngineError, RiskRejectReason};
use crate::ledger::PortfolioLedger;
use crate::paper::utc_day_index;
use crate::risk_gate::RiskGate;
use crate::stats::{deflated_sharpe, probabilistic_sharpe};
use crate::strategy::{Strategy, StrategyContext};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use stockwise_bus::{
    BusEvent, EventEnvelope, EventPriority, MonotonicSeq, ReplayQueue, SimulatedClock,
};
use stockwise_types::{
    Currency, ExecutionEvent, Fill, InstrumentId, MarketEvent, Money, OrderIntent, OrderType,
    Price, Qty, RiskLimits, Side, TimeInForce,
};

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
    /// Number of position-reducing / closing fills.
    pub trades: usize,
    /// Number of closing fills with strictly positive net realized P&L.
    pub winning_trades: usize,
    /// Win rate (`winning_trades / trades`), clamped to `[0.0, 1.0]`.
    pub win_rate: Option<f64>,
    /// Gross profit divided by gross loss across closing fills (`None` if zero losses).
    pub profit_factor: Option<f64>,
    /// Cumulative exact `Decimal` fees paid across all fills.
    pub total_fees: Decimal,
    /// Ordered list of executed fills.
    pub fills: Vec<Fill>,
    /// Mark-to-market equity curve sampled after each market event `(ts_ns, equity)`.
    pub equity_curve: Vec<(i64, Decimal)>,
}

#[derive(Debug, Clone)]
struct RestingOrder {
    client_order_id: String,
    venue_order_id: String,
    instrument: InstrumentId,
    side: Side,
    qty: Qty,
    order_type: OrderType,
    _tif: TimeInForce,
}

fn event_mark_price(event: &MarketEvent) -> Option<Price> {
    match event {
        MarketEvent::Bar(bar) => Some(bar.close),
        MarketEvent::Tick(tick) => Some(tick.last),
        MarketEvent::BookSnapshot(book) => book.mid().and_then(|m| Price::try_new(m).ok()),
    }
}

fn check_resting_trigger(
    order: &mut RestingOrder,
    event: &MarketEvent,
    cost_model: &CostModel,
) -> Result<Option<Price>, EngineError> {
    let mut converted_to_limit = false;
    let res = match (&order.order_type, event) {
        (OrderType::Limit { price: limit }, MarketEvent::Bar(bar)) => match order.side {
            Side::Buy if bar.low <= *limit => Some((*limit).min(bar.open)),
            Side::Sell if bar.high >= *limit => Some((*limit).max(bar.open)),
            _ => None,
        },
        (OrderType::Limit { price: limit }, MarketEvent::Tick(tick)) => match order.side {
            Side::Buy => {
                let ask = tick.ask.unwrap_or(tick.last);
                (ask <= *limit).then(|| (*limit).min(ask))
            }
            Side::Sell => {
                let bid = tick.bid.unwrap_or(tick.last);
                (bid >= *limit).then(|| (*limit).max(bid))
            }
        },
        (OrderType::Limit { price: limit }, MarketEvent::BookSnapshot(book)) => match order.side {
            Side::Buy => book
                .best_ask()
                .filter(|ask| *ask <= *limit)
                .map(|ask| (*limit).min(ask)),
            Side::Sell => book
                .best_bid()
                .filter(|bid| *bid >= *limit)
                .map(|bid| (*limit).max(bid)),
        },
        (OrderType::Stop { trigger }, MarketEvent::Bar(bar)) => match order.side {
            Side::Buy if bar.high >= *trigger => {
                let base = (*trigger).max(bar.open);
                Some(try_slip(cost_model, Side::Buy, base)?)
            }
            Side::Sell if bar.low <= *trigger => {
                let base = (*trigger).min(bar.open);
                Some(try_slip(cost_model, Side::Sell, base)?)
            }
            _ => None,
        },
        (OrderType::Stop { trigger }, MarketEvent::Tick(tick)) => match order.side {
            Side::Buy if tick.last >= *trigger => Some(try_slip(cost_model, Side::Buy, tick.last)?),
            Side::Sell if tick.last <= *trigger => {
                Some(try_slip(cost_model, Side::Sell, tick.last)?)
            }
            _ => None,
        },
        (OrderType::Stop { trigger }, MarketEvent::BookSnapshot(book)) => match order.side {
            Side::Buy => {
                if let Some(ask) = book.best_ask()
                    && ask >= *trigger
                {
                    Some(try_slip(cost_model, Side::Buy, ask)?)
                } else {
                    None
                }
            }
            Side::Sell => {
                if let Some(bid) = book.best_bid()
                    && bid <= *trigger
                {
                    Some(try_slip(cost_model, Side::Sell, bid)?)
                } else {
                    None
                }
            }
        },
        (OrderType::StopLimit { trigger, limit }, MarketEvent::Bar(bar)) => {
            let triggered = match order.side {
                Side::Buy => bar.high >= *trigger,
                Side::Sell => bar.low <= *trigger,
            };
            if triggered {
                converted_to_limit = true;
                match order.side {
                    Side::Buy if bar.low <= *limit => Some((*limit).min(bar.open)),
                    Side::Sell if bar.high >= *limit => Some((*limit).max(bar.open)),
                    _ => None,
                }
            } else {
                None
            }
        }
        (OrderType::StopLimit { trigger, limit }, MarketEvent::Tick(tick)) => {
            let triggered = match order.side {
                Side::Buy => tick.last >= *trigger,
                Side::Sell => tick.last <= *trigger,
            };
            if triggered {
                converted_to_limit = true;
                match order.side {
                    Side::Buy => {
                        let ask = tick.ask.unwrap_or(tick.last);
                        (ask <= *limit).then(|| (*limit).min(ask))
                    }
                    Side::Sell => {
                        let bid = tick.bid.unwrap_or(tick.last);
                        (bid >= *limit).then(|| (*limit).max(bid))
                    }
                }
            } else {
                None
            }
        }
        (OrderType::StopLimit { trigger, limit }, MarketEvent::BookSnapshot(book)) => {
            let triggered = match order.side {
                Side::Buy => book.best_ask().is_some_and(|ask| ask >= *trigger),
                Side::Sell => book.best_bid().is_some_and(|bid| bid <= *trigger),
            };
            if triggered {
                converted_to_limit = true;
                match order.side {
                    Side::Buy => book
                        .best_ask()
                        .filter(|ask| *ask <= *limit)
                        .map(|ask| (*limit).min(ask)),
                    Side::Sell => book
                        .best_bid()
                        .filter(|bid| *bid >= *limit)
                        .map(|bid| (*limit).max(bid)),
                }
            } else {
                None
            }
        }
        (OrderType::Market, _) => None,
    };

    if converted_to_limit && let OrderType::StopLimit { limit, .. } = order.order_type {
        order.order_type = OrderType::Limit { price: limit };
    }
    Ok(res)
}

fn try_slip(cost_model: &CostModel, side: Side, base: Price) -> Result<Price, EngineError> {
    cost_model
        .try_fill_price(side, base)
        .ok_or(EngineError::InvalidSlippage {
            side,
            price: base.as_decimal(),
            slippage_bps: cost_model.slippage_bps,
        })
}

struct BookMatchPreview {
    fill_price: Price,
    fill_qty: Qty,
    consumed: Vec<(usize, Decimal)>,
}

fn preview_book_depth(
    book: &stockwise_types::OrderBookL2,
    side: Side,
    limit: Option<Price>,
    qty: Qty,
    tif: TimeInForce,
) -> Option<BookMatchPreview> {
    let mut levels: Vec<(usize, Price, Decimal)> = match side {
        Side::Buy => book
            .asks
            .iter()
            .enumerate()
            .filter(|(_, l)| {
                l.qty.as_decimal() > Decimal::ZERO && limit.is_none_or(|lim| l.price <= lim)
            })
            .map(|(i, l)| (i, l.price, l.qty.as_decimal()))
            .collect(),
        Side::Sell => book
            .bids
            .iter()
            .enumerate()
            .filter(|(_, l)| {
                l.qty.as_decimal() > Decimal::ZERO && limit.is_none_or(|lim| l.price >= lim)
            })
            .map(|(i, l)| (i, l.price, l.qty.as_decimal()))
            .collect(),
    };
    match side {
        Side::Buy => levels.sort_by_key(|(_, px, _)| *px),
        Side::Sell => levels.sort_by(|(_, px_a, _), (_, px_b, _)| px_b.cmp(px_a)),
    }

    let want = qty.as_decimal();
    let mut remaining = want;
    let mut filled = Decimal::ZERO;
    let mut notional = Decimal::ZERO;
    let mut consumed = Vec::new();
    for (idx, px, avail) in levels {
        if remaining <= Decimal::ZERO {
            break;
        }
        let take = remaining.min(avail);
        filled += take;
        notional += take * px.as_decimal();
        remaining -= take;
        consumed.push((idx, take));
    }

    if filled <= Decimal::ZERO {
        return None;
    }
    if tif == TimeInForce::Fok && filled < want {
        return None;
    }
    let avg_px = notional.checked_div(filled)?;
    let fill_price = Price::try_new(avg_px).ok()?;
    Some(BookMatchPreview {
        fill_price,
        fill_qty: Qty::new(filled),
        consumed,
    })
}

fn commit_book_depth(
    book: &mut stockwise_types::OrderBookL2,
    side: Side,
    consumed: Vec<(usize, Decimal)>,
) {
    let book_levels = match side {
        Side::Buy => &mut book.asks,
        Side::Sell => &mut book.bids,
    };
    for (idx, take) in consumed {
        let next = book_levels[idx].qty.as_decimal() - take;
        book_levels[idx].qty = Qty::new(next.max(Decimal::ZERO));
    }
}

fn match_book_depth(
    book: &mut stockwise_types::OrderBookL2,
    side: Side,
    limit: Option<Price>,
    qty: Qty,
    tif: TimeInForce,
) -> Option<(Price, Qty)> {
    let preview = preview_book_depth(book, side, limit, qty, tif)?;
    commit_book_depth(book, side, preview.consumed);
    Some((preview.fill_price, preview.fill_qty))
}

fn immediate_fill_at_price(
    order_type: OrderType,
    side: Side,
    qty: Qty,
    ref_px: Option<Price>,
    cost_model: &CostModel,
) -> Result<Option<(Price, Qty)>, EngineError> {
    let Some(px) = ref_px else {
        return Ok(None);
    };
    match order_type {
        OrderType::Limit { price: limit } => {
            let marketable = match side {
                Side::Buy => px <= limit,
                Side::Sell => px >= limit,
            };
            Ok(marketable.then_some((px, qty)))
        }
        OrderType::Stop { trigger } => {
            let triggered = match side {
                Side::Buy => px >= trigger,
                Side::Sell => px <= trigger,
            };
            if triggered {
                Ok(Some((try_slip(cost_model, side, px)?, qty)))
            } else {
                Ok(None)
            }
        }
        OrderType::StopLimit { trigger, limit } => {
            let triggered = match side {
                Side::Buy => px >= trigger,
                Side::Sell => px <= trigger,
            };
            let marketable = match side {
                Side::Buy => px <= limit,
                Side::Sell => px >= limit,
            };
            Ok((triggered && marketable).then_some((px, qty)))
        }
        OrderType::Market => Ok(Some((try_slip(cost_model, side, px)?, qty))),
    }
}

fn immediate_fill_for_tif(
    order_type: OrderType,
    side: Side,
    qty: Qty,
    tif: TimeInForce,
    event: &mut MarketEvent,
    cost_model: &CostModel,
) -> Result<Option<(Price, Qty)>, EngineError> {
    match (order_type, event) {
        (OrderType::Limit { price: limit }, MarketEvent::Bar(bar)) => {
            let marketable = match side {
                Side::Buy => bar.close <= limit,
                Side::Sell => bar.close >= limit,
            };
            Ok(marketable.then_some((bar.close, qty)))
        }
        (OrderType::Limit { price: limit }, MarketEvent::Tick(tick)) => {
            let px = match side {
                Side::Buy => tick.ask.unwrap_or(tick.last),
                Side::Sell => tick.bid.unwrap_or(tick.last),
            };
            let marketable = match side {
                Side::Buy => px <= limit,
                Side::Sell => px >= limit,
            };
            Ok(marketable.then_some((px, qty)))
        }
        (OrderType::Limit { price: limit }, MarketEvent::BookSnapshot(book)) => {
            Ok(match_book_depth(book, side, Some(limit), qty, tif))
        }
        (OrderType::Stop { trigger }, MarketEvent::Bar(bar)) => {
            let triggered = match side {
                Side::Buy => bar.close >= trigger,
                Side::Sell => bar.close <= trigger,
            };
            if triggered {
                Ok(Some((try_slip(cost_model, side, bar.close)?, qty)))
            } else {
                Ok(None)
            }
        }
        (OrderType::Stop { trigger }, MarketEvent::Tick(tick)) => {
            let triggered = match side {
                Side::Buy => tick.last >= trigger,
                Side::Sell => tick.last <= trigger,
            };
            if triggered {
                Ok(Some((try_slip(cost_model, side, tick.last)?, qty)))
            } else {
                Ok(None)
            }
        }
        (OrderType::Stop { trigger }, MarketEvent::BookSnapshot(book)) => {
            let triggered = match side {
                Side::Buy => book.best_ask().is_some_and(|a| a >= trigger),
                Side::Sell => book.best_bid().is_some_and(|b| b <= trigger),
            };
            if !triggered {
                return Ok(None);
            }
            if let Some((base_px, fill_qty)) = match_book_depth(book, side, None, qty, tif) {
                Ok(Some((try_slip(cost_model, side, base_px)?, fill_qty)))
            } else {
                Ok(None)
            }
        }
        (OrderType::StopLimit { trigger, limit }, MarketEvent::Bar(bar)) => {
            let triggered = match side {
                Side::Buy => bar.close >= trigger,
                Side::Sell => bar.close <= trigger,
            };
            let marketable = match side {
                Side::Buy => bar.close <= limit,
                Side::Sell => bar.close >= limit,
            };
            Ok((triggered && marketable).then_some((bar.close, qty)))
        }
        (OrderType::StopLimit { trigger, limit }, MarketEvent::Tick(tick)) => {
            let triggered = match side {
                Side::Buy => tick.last >= trigger,
                Side::Sell => tick.last <= trigger,
            };
            if !triggered {
                return Ok(None);
            }
            let px = match side {
                Side::Buy => tick.ask.unwrap_or(tick.last),
                Side::Sell => tick.bid.unwrap_or(tick.last),
            };
            let marketable = match side {
                Side::Buy => px <= limit,
                Side::Sell => px >= limit,
            };
            Ok(marketable.then_some((px, qty)))
        }
        (OrderType::StopLimit { trigger, limit }, MarketEvent::BookSnapshot(book)) => {
            let triggered = match side {
                Side::Buy => book.best_ask().is_some_and(|a| a >= trigger),
                Side::Sell => book.best_bid().is_some_and(|b| b <= trigger),
            };
            if !triggered {
                return Ok(None);
            }
            Ok(match_book_depth(book, side, Some(limit), qty, tif))
        }
        (OrderType::Market, _) => Ok(None),
    }
}

#[allow(clippy::too_many_arguments)]
fn check_resting_weight(
    resting: &BTreeMap<String, RestingOrder>,
    exclude_cid: Option<&str>,
    instrument: &InstrumentId,
    side: Side,
    order_qty: Qty,
    eval_px: Price,
    multiplier: Decimal,
    currency: Currency,
    ledger: &PortfolioLedger,
    marks: &BTreeMap<InstrumentId, Price>,
    limits: &RiskLimits,
) -> Result<(), RiskRejectReason> {
    let mut pending_buy = Decimal::ZERO;
    let mut pending_sell = Decimal::ZERO;
    for (cid, ord) in resting {
        if Some(cid.as_str()) == exclude_cid || ord.instrument != *instrument {
            continue;
        }
        match ord.side {
            Side::Buy => pending_buy += ord.qty.as_decimal(),
            Side::Sell => pending_sell += ord.qty.as_decimal(),
        }
    }
    if pending_buy.is_zero() && pending_sell.is_zero() {
        return Ok(());
    }
    let cur_qty = ledger
        .position(instrument)
        .map_or(Decimal::ZERO, |p| p.net_qty());
    let current_notional = cur_qty
        .abs()
        .checked_mul(eval_px.as_decimal())
        .and_then(|v| v.checked_mul(multiplier))
        .ok_or_else(|| RiskRejectReason::InvalidOrder("current notional overflow".into()))?;
    let projected_qty = match side {
        Side::Buy => cur_qty + pending_buy + order_qty.as_decimal(),
        Side::Sell => cur_qty - pending_sell - order_qty.as_decimal(),
    };
    let projected_notional = projected_qty
        .abs()
        .checked_mul(eval_px.as_decimal())
        .and_then(|v| v.checked_mul(multiplier))
        .ok_or_else(|| RiskRejectReason::InvalidOrder("projected notional overflow".into()))?;
    if projected_notional <= current_notional {
        return Ok(());
    }
    let equity = if marks.contains_key(instrument) {
        ledger.equity(currency, marks)
    } else {
        let mut with_ref = marks.clone();
        with_ref.insert(instrument.clone(), eval_px);
        ledger.equity(currency, &with_ref)
    }
    .map_err(|e| RiskRejectReason::InvalidOrder(e.to_string()))?;
    if equity <= Decimal::ZERO {
        return Err(RiskRejectReason::PositionWeightExceeded {
            projected_weight_pct: dec!(100),
            limit_pct: limits.max_position_weight_pct,
        });
    }
    let projected_weight_pct = projected_notional
        .checked_mul(dec!(100))
        .and_then(|v| v.checked_div(equity))
        .ok_or_else(|| RiskRejectReason::InvalidOrder("weight calculation overflow".into()))?;
    if projected_weight_pct > limits.max_position_weight_pct {
        return Err(RiskRejectReason::PositionWeightExceeded {
            projected_weight_pct,
            limit_pct: limits.max_position_weight_pct,
        });
    }
    Ok(())
}

fn eval_price_for_order(order_type: OrderType, ref_px: Option<Price>) -> Option<Price> {
    match order_type {
        OrderType::Market => ref_px,
        OrderType::Limit { price } => Some(price),
        OrderType::Stop { trigger } => Some(trigger),
        OrderType::StopLimit { limit, .. } => Some(limit),
    }
}

fn would_open_short(ledger: &PortfolioLedger, inst: &InstrumentId, side: Side, qty: Qty) -> bool {
    if side != Side::Sell {
        return false;
    }
    let cur = ledger.position(inst).map_or(Decimal::ZERO, |p| p.net_qty());
    cur - qty.as_decimal() < Decimal::ZERO
}

fn is_closing_fill(ledger: &PortfolioLedger, inst: &InstrumentId, side: Side) -> bool {
    let cur = ledger.position(inst).map_or(Decimal::ZERO, |p| p.net_qty());
    (cur > Decimal::ZERO && side == Side::Sell) || (cur < Decimal::ZERO && side == Side::Buy)
}

/// Run a deterministic event-driven historical replay over `events`.
pub fn run_replay(
    strategy: &mut dyn Strategy,
    events: &[MarketEvent],
    cfg: &ReplayConfig,
) -> Result<ReplayResult, EngineError> {
    cfg.risk_limits.validate()?;
    let currency: Currency = cfg.initial_cash.currency;
    let multiplier = Decimal::ONE;

    let clock = SimulatedClock::new(events.iter().map(MarketEvent::ts_ns).min().unwrap_or(0));
    let mut queue = ReplayQueue::new();
    for event in events {
        queue.try_push(event.ts_ns(), BusEvent::Market(event.clone()))?;
    }

    let mut ledger = PortfolioLedger::new();
    ledger.deposit(cfg.initial_cash)?;
    let mut risk_gate = RiskGate::new(cfg.risk_limits);
    let mut last_prices: BTreeMap<InstrumentId, Price> = BTreeMap::new();
    let mut resting: BTreeMap<String, RestingOrder> = BTreeMap::new();
    let mut equity_curve: Vec<(i64, Decimal)> = Vec::with_capacity(events.len());
    let mut total_fees = Decimal::ZERO;
    let mut trades = 0usize;
    let mut winning_trades = 0usize;
    let mut gross_profit = Decimal::ZERO;
    let mut gross_loss = Decimal::ZERO;
    let mut venue_seq = 0u64;
    let mut exec_seq = 0u64;
    let mut current_utc_day: Option<i64> = None;

    let mut next_venue_id = || {
        venue_seq = venue_seq.saturating_add(1);
        format!("sim-{venue_seq}")
    };

    while let Some(env) = queue.pop_next(&clock) {
        match env.payload {
            BusEvent::Execution(exec) => {
                let exec_env =
                    EventEnvelope::new(env.seq, env.ts_ns, EventPriority::Execution, exec);
                let ctx = StrategyContext::new(&clock, &ledger, &last_prices);
                strategy.on_execution(&exec_env, &ctx);
            }
            BusEvent::KillSwitch { .. } => {
                risk_gate.set_kill_switch(true);
            }
            BusEvent::Order(_) => {}
            BusEvent::Market(market_event) => {
                let day = utc_day_index(env.ts_ns);
                if let Some(prev_day) = current_utc_day {
                    if day > prev_day {
                        ledger.reset_daily_pnl();
                        current_utc_day = Some(day);
                    }
                } else {
                    current_utc_day = Some(day);
                }

                let inst = market_event.instrument().clone();
                if let Some(mark) = event_mark_price(&market_event) {
                    last_prices.insert(inst.clone(), mark);
                }

                // 1. Evaluate resting limit/stop orders for this instrument.
                let mut filled_ids = Vec::new();
                let mut resting_events = Vec::new();
                for (cid, order) in &mut resting {
                    if order.instrument != inst {
                        continue;
                    }
                    if let Some(fill_px) =
                        check_resting_trigger(order, &market_event, &cfg.cost_model)?
                    {
                        if !cfg.allow_short
                            && would_open_short(&ledger, &inst, order.side, order.qty)
                        {
                            filled_ids.push(cid.clone());
                            resting_events.push(ExecutionEvent::Rejected {
                                client_order_id: cid.clone(),
                                reason: "short selling disabled".into(),
                            });
                            continue;
                        }
                        let closing = is_closing_fill(&ledger, &inst, order.side);
                        let fee = cfg
                            .cost_model
                            .compute_fees(order.side, fill_px, order.qty, multiplier, currency);
                        let fill = Fill {
                            client_order_id: order.client_order_id.clone(),
                            venue_order_id: order.venue_order_id.clone(),
                            instrument: inst.clone(),
                            side: order.side,
                            fill_price: fill_px,
                            fill_qty: order.qty,
                            fee,
                            ts_ns: env.ts_ns,
                        };
                        let realized = ledger.apply_fill(&fill, currency, multiplier)?;
                        total_fees = total_fees
                            .checked_add(fee.amount)
                            .ok_or(EngineError::Overflow("total fees"))?;
                        if closing {
                            trades += 1;
                            if realized > Decimal::ZERO {
                                winning_trades += 1;
                                gross_profit += realized;
                            } else if realized < Decimal::ZERO {
                                gross_loss += realized.abs();
                            }
                        }
                        filled_ids.push(cid.clone());
                        resting_events.push(ExecutionEvent::Filled(fill));
                    }
                }
                for cid in filled_ids {
                    resting.remove(&cid);
                }
                for exec in resting_events {
                    exec_seq = exec_seq.saturating_add(1);
                    let exec_env = EventEnvelope::new(
                        MonotonicSeq(exec_seq),
                        env.ts_ns,
                        EventPriority::Execution,
                        exec,
                    );
                    let ctx = StrategyContext::new(&clock, &ledger, &last_prices);
                    strategy.on_execution(&exec_env, &ctx);
                }

                // 2. Invoke strategy with identical write-once callback.
                let market_env = EventEnvelope::new(
                    env.seq,
                    env.ts_ns,
                    EventPriority::Market,
                    market_event.clone(),
                );
                let intents = {
                    let ctx = StrategyContext::new(&clock, &ledger, &last_prices);
                    strategy.on_event(&market_env, &ctx)
                };

                // 3. Route emitted intents through RiskGate + matching + CostModel + Ledger.
                let mut immediate_execs = Vec::new();
                let mut working_event = market_event.clone();
                for intent in intents {
                    match intent {
                        OrderIntent::Cancel {
                            client_order_id, ..
                        } => {
                            if resting.remove(&client_order_id).is_some() {
                                immediate_execs.push(ExecutionEvent::Cancelled { client_order_id });
                            } else {
                                immediate_execs.push(ExecutionEvent::Rejected {
                                    client_order_id,
                                    reason: "order not found".into(),
                                });
                            }
                        }
                        OrderIntent::Amend {
                            client_order_id,
                            instrument: ref amend_inst,
                            new_qty,
                            new_limit,
                        } => {
                            let ref_px = last_prices.get(amend_inst).copied();
                            let Some(existing_snapshot) = resting
                                .get(&client_order_id)
                                .map(|o| (o.side, o.qty, o.order_type))
                            else {
                                immediate_execs.push(ExecutionEvent::Rejected {
                                    client_order_id,
                                    reason: "order not found".into(),
                                });
                                continue;
                            };
                            let (existing_side, existing_qty, existing_ot) = existing_snapshot;
                            let amend_intent = OrderIntent::Amend {
                                client_order_id: client_order_id.clone(),
                                instrument: amend_inst.clone(),
                                new_qty,
                                new_limit,
                            };
                            if let Err(reason) = risk_gate.check_amend(
                                &amend_intent,
                                existing_side,
                                existing_qty,
                                existing_ot,
                                ref_px,
                                multiplier,
                                currency,
                                &ledger,
                                &last_prices,
                                env.ts_ns,
                            ) {
                                immediate_execs.push(ExecutionEvent::Rejected {
                                    client_order_id,
                                    reason: reason.to_string(),
                                });
                                continue;
                            }
                            let eff_qty = new_qty.unwrap_or(existing_qty);
                            let eff_ot = crate::risk_gate::effective_amend_order_type(
                                existing_ot,
                                new_limit,
                            );
                            if let Some(eval_px) = eval_price_for_order(eff_ot, ref_px)
                                && let Err(reason) = check_resting_weight(
                                    &resting,
                                    Some(&client_order_id),
                                    amend_inst,
                                    existing_side,
                                    eff_qty,
                                    eval_px,
                                    multiplier,
                                    currency,
                                    &ledger,
                                    &last_prices,
                                    &cfg.risk_limits,
                                )
                            {
                                immediate_execs.push(ExecutionEvent::Rejected {
                                    client_order_id,
                                    reason: reason.to_string(),
                                });
                                continue;
                            }
                            if let Some(existing) = resting.get_mut(&client_order_id) {
                                existing.qty = eff_qty;
                                existing.order_type = eff_ot;
                                immediate_execs.push(ExecutionEvent::Accepted {
                                    client_order_id,
                                    venue_order_id: existing.venue_order_id.clone(),
                                });
                            }
                        }
                        OrderIntent::Submit {
                            client_order_id,
                            instrument,
                            side,
                            qty,
                            order_type,
                            tif,
                        } => {
                            let ref_px = last_prices.get(&instrument).copied();
                            let submit = OrderIntent::Submit {
                                client_order_id: client_order_id.clone(),
                                instrument: instrument.clone(),
                                side,
                                qty,
                                order_type,
                                tif,
                            };
                            if let Err(reason) = risk_gate.check_order(
                                &submit,
                                ref_px,
                                multiplier,
                                currency,
                                &ledger,
                                &last_prices,
                                env.ts_ns,
                            ) {
                                immediate_execs.push(ExecutionEvent::Rejected {
                                    client_order_id,
                                    reason: reason.to_string(),
                                });
                                continue;
                            }
                            if let Some(eval_px) = eval_price_for_order(order_type, ref_px)
                                && let Err(reason) = check_resting_weight(
                                    &resting,
                                    None,
                                    &instrument,
                                    side,
                                    qty,
                                    eval_px,
                                    multiplier,
                                    currency,
                                    &ledger,
                                    &last_prices,
                                    &cfg.risk_limits,
                                )
                            {
                                immediate_execs.push(ExecutionEvent::Rejected {
                                    client_order_id,
                                    reason: reason.to_string(),
                                });
                                continue;
                            }
                            if !cfg.allow_short && would_open_short(&ledger, &instrument, side, qty)
                            {
                                immediate_execs.push(ExecutionEvent::Rejected {
                                    client_order_id,
                                    reason: "short selling disabled".into(),
                                });
                                continue;
                            }

                            let venue_order_id = next_venue_id();
                            match order_type {
                                OrderType::Market => {
                                    let matched = if instrument == inst
                                        && let MarketEvent::BookSnapshot(book) = &mut working_event
                                    {
                                        match preview_book_depth(book, side, None, qty, tif) {
                                            Some(preview) => {
                                                let exec_px = try_slip(
                                                    &cfg.cost_model,
                                                    side,
                                                    preview.fill_price,
                                                )?;
                                                let exec_notional = preview
                                                    .fill_qty
                                                    .as_decimal()
                                                    .checked_mul(exec_px.as_decimal())
                                                    .and_then(|v| v.checked_mul(multiplier))
                                                    .ok_or(EngineError::Overflow(
                                                        "executable book notional",
                                                    ))?;
                                                if exec_notional
                                                    > cfg.risk_limits.max_order_notional
                                                {
                                                    immediate_execs.push(
                                                        ExecutionEvent::Rejected {
                                                            client_order_id,
                                                            reason: RiskRejectReason::OrderNotionalExceeded {
                                                                notional: exec_notional,
                                                                limit: cfg.risk_limits.max_order_notional,
                                                            }
                                                            .to_string(),
                                                        },
                                                    );
                                                    continue;
                                                }
                                                commit_book_depth(book, side, preview.consumed);
                                                Some((exec_px, preview.fill_qty))
                                            }
                                            None => None,
                                        }
                                    } else {
                                        let base_px = ref_px.ok_or_else(|| {
                                            EngineError::MissingReferencePrice(instrument.clone())
                                        })?;
                                        Some((try_slip(&cfg.cost_model, side, base_px)?, qty))
                                    };
                                    if let Some((fill_px, fill_qty)) = matched {
                                        let closing = is_closing_fill(&ledger, &instrument, side);
                                        let fee = cfg.cost_model.compute_fees(
                                            side, fill_px, fill_qty, multiplier, currency,
                                        );
                                        let fill = Fill {
                                            client_order_id: client_order_id.clone(),
                                            venue_order_id,
                                            instrument,
                                            side,
                                            fill_price: fill_px,
                                            fill_qty,
                                            fee,
                                            ts_ns: env.ts_ns,
                                        };
                                        let realized =
                                            ledger.apply_fill(&fill, currency, multiplier)?;
                                        total_fees = total_fees
                                            .checked_add(fee.amount)
                                            .ok_or(EngineError::Overflow("total fees"))?;
                                        if closing {
                                            trades += 1;
                                            if realized > Decimal::ZERO {
                                                winning_trades += 1;
                                                gross_profit += realized;
                                            } else if realized < Decimal::ZERO {
                                                gross_loss += realized.abs();
                                            }
                                        }
                                        immediate_execs.push(ExecutionEvent::Filled(fill));
                                        if fill_qty.as_decimal() < qty.as_decimal() {
                                            immediate_execs.push(ExecutionEvent::Cancelled {
                                                client_order_id,
                                            });
                                        }
                                    } else {
                                        immediate_execs
                                            .push(ExecutionEvent::Cancelled { client_order_id });
                                    }
                                }
                                OrderType::Limit { .. }
                                | OrderType::Stop { .. }
                                | OrderType::StopLimit { .. } => {
                                    if matches!(tif, TimeInForce::Ioc | TimeInForce::Fok) {
                                        let matched = if instrument == inst {
                                            immediate_fill_for_tif(
                                                order_type,
                                                side,
                                                qty,
                                                tif,
                                                &mut working_event,
                                                &cfg.cost_model,
                                            )?
                                        } else {
                                            immediate_fill_at_price(
                                                order_type,
                                                side,
                                                qty,
                                                ref_px,
                                                &cfg.cost_model,
                                            )?
                                        };
                                        if let Some((fill_px, fill_qty)) = matched {
                                            let closing =
                                                is_closing_fill(&ledger, &instrument, side);
                                            let fee = cfg.cost_model.compute_fees(
                                                side, fill_px, fill_qty, multiplier, currency,
                                            );
                                            let fill = Fill {
                                                client_order_id: client_order_id.clone(),
                                                venue_order_id,
                                                instrument,
                                                side,
                                                fill_price: fill_px,
                                                fill_qty,
                                                fee,
                                                ts_ns: env.ts_ns,
                                            };
                                            let realized =
                                                ledger.apply_fill(&fill, currency, multiplier)?;
                                            total_fees = total_fees
                                                .checked_add(fee.amount)
                                                .ok_or(EngineError::Overflow("total fees"))?;
                                            if closing {
                                                trades += 1;
                                                if realized > Decimal::ZERO {
                                                    winning_trades += 1;
                                                    gross_profit += realized;
                                                } else if realized < Decimal::ZERO {
                                                    gross_loss += realized.abs();
                                                }
                                            }
                                            immediate_execs.push(ExecutionEvent::Filled(fill));
                                            if fill_qty.as_decimal() < qty.as_decimal() {
                                                immediate_execs.push(ExecutionEvent::Cancelled {
                                                    client_order_id,
                                                });
                                            }
                                        } else {
                                            immediate_execs.push(ExecutionEvent::Cancelled {
                                                client_order_id,
                                            });
                                        }
                                    } else {
                                        let order = RestingOrder {
                                            client_order_id: client_order_id.clone(),
                                            venue_order_id: venue_order_id.clone(),
                                            instrument,
                                            side,
                                            qty,
                                            order_type,
                                            _tif: tif,
                                        };
                                        resting.insert(client_order_id.clone(), order);
                                        immediate_execs.push(ExecutionEvent::Accepted {
                                            client_order_id,
                                            venue_order_id,
                                        });
                                    }
                                }
                            }
                        }
                    }
                }

                for exec in immediate_execs {
                    exec_seq = exec_seq.saturating_add(1);
                    let exec_env = EventEnvelope::new(
                        MonotonicSeq(exec_seq),
                        env.ts_ns,
                        EventPriority::Execution,
                        exec,
                    );
                    let ctx = StrategyContext::new(&clock, &ledger, &last_prices);
                    strategy.on_execution(&exec_env, &ctx);
                }

                // 4. Mark portfolio equity after settling this market event.
                let equity = ledger.equity(currency, &last_prices)?;
                equity_curve.push((env.ts_ns, equity));
            }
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
    let (sharpe, sortino, psr, dsr) =
        compute_return_ratios(&period_returns(cfg.initial_cash.amount, &equity_curve));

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
        fills: ledger.fills,
        equity_curve,
    })
}

/// One return per timestamp, starting from `initial_cash`. The equity curve has a point per event,
/// so a multi-symbol replay repeats timestamps; only the last equity at each one counts.
fn period_returns(initial_cash: Decimal, equity_curve: &[(i64, Decimal)]) -> Vec<f64> {
    let mut prev = initial_cash;
    equity_curve
        .chunk_by(|a, b| a.0 == b.0)
        .filter_map(<[_]>::last)
        .map(|&(_, equity)| {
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
    /// Portfolio return at each timestamp (not each event), starting from the initial cash.
    #[must_use]
    pub fn period_returns(&self) -> Vec<f64> {
        period_returns(self.initial_cash.amount, &self.equity_curve)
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

fn compute_return_ratios(returns: &[f64]) -> (Option<f64>, Option<f64>, Option<f64>, Option<f64>) {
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
    let sharpe = Some(per_period_sr * TRADING_DAYS_PER_YEAR.sqrt());

    let downside_var = returns
        .iter()
        .map(|r| {
            let d = r.min(0.0);
            d * d
        })
        .sum::<f64>()
        / nf;
    let sortino = (downside_var.is_finite() && downside_var > 0.0)
        .then(|| (mean / downside_var.sqrt()) * TRADING_DAYS_PER_YEAR.sqrt());

    let psr = probabilistic_sharpe(per_period_sr, 0.0, n, skew, kurt);
    let dsr = deflated_sharpe(per_period_sr, 0.0, 1, n, skew, kurt);
    (sharpe, sortino, psr, dsr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategies::SmaCrossStrategy;
    use rust_decimal_macros::dec;
    use stockwise_types::Bar;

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

        // allow_short = true fills short @ 100 * (1 - 0.001) = 99.90 and covers @ 110 * 1.001 = 110.11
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
        assert_eq!(r_short.fills[0].fill_price.as_decimal(), dec!(99.90));
        assert_eq!(r_short.fills[1].fill_price.as_decimal(), dec!(110.11));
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
            make_bar(&inst, day0 + 2_000, 80, 81, 79, 80), // sell loss = -200 breaches max_daily_loss=100
            make_bar(&inst, day0 + 3_000, 80, 81, 79, 80), // same UTC day -> blocked
            make_bar(&inst, day1 + 1_000, 80, 81, 79, 80), // next UTC day -> allowed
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
        let rets = period_returns(dec!(100000), &curve);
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
