//! Deterministic pre-trade `RiskGate` enforcing kill switch, notional, weight,
//! daily loss, allowlist, and order throttling limits.

use crate::error::RiskRejectReason;
use crate::ledger::PortfolioLedger;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::{BTreeMap, BTreeSet};
use stockwise_types::{
    Currency, InstrumentId, OrderIntent, OrderType, Price, Qty, RiskLimits, Side, TimeInForce,
};

/// Whether a trade moves a position closer to zero without passing it.
pub(crate) fn is_strictly_reducing(cur_qty: Decimal, projected_qty: Decimal) -> bool {
    if cur_qty > Decimal::ZERO {
        projected_qty >= Decimal::ZERO && projected_qty < cur_qty
    } else if cur_qty < Decimal::ZERO {
        projected_qty <= Decimal::ZERO && projected_qty > cur_qty
    } else {
        false
    }
}

/// Whether an order shrinks a position without passing zero, both as held and after the open orders
/// on the same side (`same_side_signed_qty`) have filled.
pub(crate) fn only_reduces(
    ledger: &PortfolioLedger,
    instrument: &InstrumentId,
    signed_order: Decimal,
    same_side_signed_qty: Decimal,
) -> bool {
    let held = ledger
        .position(instrument)
        .map_or(Decimal::ZERO, |p| p.net_qty());
    let reduces = |from: Decimal| {
        from.checked_add(signed_order)
            .is_some_and(|to| is_strictly_reducing(from, to))
    };
    reduces(held) && held.checked_add(same_side_signed_qty).is_some_and(reduces)
}

fn total_daily_pnl(
    ledger: &PortfolioLedger,
    currency: Currency,
    target_instrument: &InstrumentId,
    reference_price: Option<Price>,
    marks: &BTreeMap<InstrumentId, Price>,
) -> Result<Decimal, RiskRejectReason> {
    let mut total = ledger.daily_pnl(currency);
    for pos in ledger.positions.values() {
        if pos.currency != currency || pos.net_qty().is_zero() {
            continue;
        }
        let mark = marks.get(&pos.instrument).copied().or_else(|| {
            if pos.instrument == *target_instrument {
                reference_price
            } else {
                None
            }
        });
        if let Some(m) = mark {
            let unreal = pos
                .checked_unrealized_pnl(m)
                .map_err(|e| RiskRejectReason::InvalidOrder(e.to_string()))?;
            total = total
                .checked_add(unreal)
                .ok_or_else(|| RiskRejectReason::InvalidOrder("daily pnl overflow".into()))?;
        }
    }
    Ok(total)
}

pub(crate) fn effective_amend_order_type(
    existing_order_type: OrderType,
    new_limit: Option<Price>,
) -> OrderType {
    match (existing_order_type, new_limit) {
        (OrderType::Stop { trigger } | OrderType::StopLimit { trigger, .. }, Some(limit)) => {
            OrderType::StopLimit { trigger, limit }
        }
        (_, Some(price)) => OrderType::Limit { price },
        (other, None) => other,
    }
}

/// The price an order is expected to trade at, or the worse one its own terms allow, for the size
/// and position limits. `None` for a market order without a reference price.
///
/// A sell limit far below the market sells at the market, and a buy stop below it has already
/// triggered, so neither may be measured at its own price.
pub(crate) fn expected_price(
    order_type: OrderType,
    side: Side,
    reference_price: Option<Price>,
) -> Option<Price> {
    let at_least = |own: Price| reference_price.map_or(own, |now| own.max(now));
    match (order_type, side) {
        (OrderType::Market, _) => reference_price,
        (OrderType::Limit { price }, Side::Buy) => Some(price),
        (OrderType::Limit { price }, Side::Sell) => Some(at_least(price)),
        (OrderType::Stop { trigger }, Side::Buy) => Some(at_least(trigger)),
        (OrderType::Stop { trigger }, Side::Sell) => Some(trigger),
        (OrderType::StopLimit { limit, .. }, Side::Buy) => Some(limit),
        (OrderType::StopLimit { trigger, limit }, Side::Sell) => {
            Some(limit.max(reference_price.map_or(trigger, |now| trigger.min(now))))
        }
    }
}

/// Stateful pre-trade risk gate shared by replay, paper, and live backplanes.
#[derive(Debug, Clone)]
pub struct RiskGate {
    limits: RiskLimits,
    symbol_allowlist: Option<BTreeSet<InstrumentId>>,
    min_order_interval_ns: Option<i64>,
    last_submit_ns: BTreeMap<InstrumentId, i64>,
}

impl RiskGate {
    /// Construct a new [`RiskGate`] enforcing `limits`.
    #[must_use]
    pub fn new(limits: RiskLimits) -> Self {
        Self {
            limits,
            symbol_allowlist: None,
            min_order_interval_ns: None,
            last_submit_ns: BTreeMap::new(),
        }
    }

    /// Restrict trading to an explicit allowlist of instruments.
    #[must_use]
    pub fn with_allowlist(mut self, symbols: impl IntoIterator<Item = InstrumentId>) -> Self {
        self.symbol_allowlist = Some(symbols.into_iter().collect());
        self
    }

    /// Enforce a minimum interval between consecutive approved orders on the same instrument.
    #[must_use]
    pub fn with_min_order_interval_ns(mut self, interval_ns: i64) -> Self {
        self.min_order_interval_ns = (interval_ns > 0).then_some(interval_ns);
        self
    }

    /// Return the currently configured [`RiskLimits`].
    #[must_use]
    pub const fn limits(&self) -> &RiskLimits {
        &self.limits
    }

    /// Arm or disarm the emergency kill switch.
    pub fn set_kill_switch(&mut self, armed: bool) {
        self.limits.kill_switch_armed = armed;
    }

    /// Record a submission timestamp for `instrument` (used for duplicate-order throttling).
    pub fn record_submit(&mut self, instrument: &InstrumentId, ts_ns: i64) {
        self.last_submit_ns.insert(instrument.clone(), ts_ns);
    }

    /// Evaluate `intent` against all configured risk controls.
    ///
    /// - `Cancel` intents always pass so open exposure can be unwound even when halted.
    /// - Strictly position-reducing `Submit` intents (moving `net_qty` closer to 0 without
    ///   flipping past 0) are permitted even when the kill switch is armed or daily loss is breached.
    /// - `Market` submit intents require `reference_price: Some(_)` and never bypass checks.
    /// - Daily loss checks include unrealized P&L when marks are available.
    /// - Approved `Submit` intents update the per-instrument throttle clock to `now_ns`.
    #[allow(clippy::too_many_arguments)]
    pub fn check_order(
        &mut self,
        intent: &OrderIntent,
        reference_price: Option<Price>,
        multiplier: Decimal,
        currency: Currency,
        ledger: &PortfolioLedger,
        marks: &BTreeMap<InstrumentId, Price>,
        now_ns: i64,
    ) -> Result<(), RiskRejectReason> {
        self.check_order_with_working(
            intent,
            reference_price,
            multiplier,
            currency,
            ledger,
            marks,
            Decimal::ZERO,
            Decimal::ZERO,
            now_ns,
        )
    }

    /// Refuse a notional above `max_order_notional`, unless the order only reduces a position.
    ///
    /// The position must shrink without passing zero, both as held and after the open orders on
    /// the same side (`same_side_signed_qty`) have filled. A waiting exit therefore uses up the
    /// position it covers, and a second one is held to the limit.
    pub(crate) fn check_notional(
        &self,
        ledger: &PortfolioLedger,
        instrument: &InstrumentId,
        signed_order: Decimal,
        same_side_signed_qty: Decimal,
        notional: Decimal,
    ) -> Result<(), RiskRejectReason> {
        let limit = self.limits.max_order_notional;
        if notional <= limit {
            return Ok(());
        }
        if only_reduces(ledger, instrument, signed_order, same_side_signed_qty) {
            return Ok(());
        }
        Err(RiskRejectReason::OrderNotionalExceeded { notional, limit })
    }

    /// Evaluate `intent` against all configured risk controls while accounting for
    /// `working_signed_qty` (remaining open buys minus sells) on the same instrument.
    /// `same_side_signed_qty` is the part of it on the order's own side.
    #[allow(clippy::too_many_arguments)]
    pub fn check_order_with_working(
        &mut self,
        intent: &OrderIntent,
        reference_price: Option<Price>,
        multiplier: Decimal,
        currency: Currency,
        ledger: &PortfolioLedger,
        marks: &BTreeMap<InstrumentId, Price>,
        working_signed_qty: Decimal,
        same_side_signed_qty: Decimal,
        now_ns: i64,
    ) -> Result<(), RiskRejectReason> {
        intent
            .validate()
            .map_err(|e| RiskRejectReason::InvalidOrder(e.to_string()))?;

        match intent {
            OrderIntent::Cancel { .. } => Ok(()),
            OrderIntent::Amend {
                instrument,
                new_qty,
                new_limit,
                ..
            } => {
                if multiplier <= Decimal::ZERO {
                    return Err(RiskRejectReason::InvalidOrder(format!(
                        "multiplier must be positive, got {multiplier}"
                    )));
                }
                if self.limits.kill_switch_armed {
                    return Err(RiskRejectReason::KillSwitchArmed);
                }
                if let Some(allow) = &self.symbol_allowlist
                    && !allow.contains(instrument)
                {
                    return Err(RiskRejectReason::SymbolNotAllowed(instrument.clone()));
                }
                let daily_pnl =
                    total_daily_pnl(ledger, currency, instrument, reference_price, marks)?;
                if daily_pnl <= -self.limits.max_daily_loss {
                    return Err(RiskRejectReason::DailyLossExceeded {
                        daily_pnl,
                        limit: self.limits.max_daily_loss,
                    });
                }
                if let Some(qty) = new_qty {
                    let px = new_limit.or(reference_price).ok_or_else(|| {
                        RiskRejectReason::MissingReferencePrice(instrument.clone())
                    })?;
                    let notional = qty
                        .as_decimal()
                        .checked_mul(px.as_decimal())
                        .and_then(|v| v.checked_mul(multiplier))
                        .ok_or_else(|| {
                            RiskRejectReason::InvalidOrder("amend notional overflow".into())
                        })?;
                    if notional > self.limits.max_order_notional {
                        return Err(RiskRejectReason::OrderNotionalExceeded {
                            notional,
                            limit: self.limits.max_order_notional,
                        });
                    }
                }
                Ok(())
            }
            OrderIntent::Submit {
                instrument,
                side,
                qty,
                order_type,
                ..
            } => {
                if multiplier <= Decimal::ZERO {
                    return Err(RiskRejectReason::InvalidOrder(format!(
                        "multiplier must be positive, got {multiplier}"
                    )));
                }

                let cur_qty = ledger
                    .position(instrument)
                    .map_or(Decimal::ZERO, |p| p.net_qty());
                let signed_order = side
                    .sign()
                    .checked_mul(qty.as_decimal())
                    .ok_or_else(|| RiskRejectReason::InvalidOrder("qty overflow".into()))?;
                let projected_qty = cur_qty.checked_add(signed_order).ok_or_else(|| {
                    RiskRejectReason::InvalidOrder("position qty overflow".into())
                })?;
                let effective_cur_qty =
                    cur_qty.checked_add(working_signed_qty).ok_or_else(|| {
                        RiskRejectReason::InvalidOrder("working position qty overflow".into())
                    })?;
                let effective_projected_qty =
                    effective_cur_qty.checked_add(signed_order).ok_or_else(|| {
                        RiskRejectReason::InvalidOrder("effective projected qty overflow".into())
                    })?;
                let reducing = is_strictly_reducing(cur_qty, projected_qty)
                    && is_strictly_reducing(effective_cur_qty, effective_projected_qty);

                if self.limits.kill_switch_armed && !reducing {
                    return Err(RiskRejectReason::KillSwitchArmed);
                }
                if let Some(allow) = &self.symbol_allowlist
                    && !allow.contains(instrument)
                {
                    return Err(RiskRejectReason::SymbolNotAllowed(instrument.clone()));
                }

                let eval_px = expected_price(*order_type, *side, reference_price)
                    .ok_or_else(|| RiskRejectReason::MissingReferencePrice(instrument.clone()))?;

                if let Some(min_ns) = self.min_order_interval_ns
                    && let Some(&prev_ns) = self.last_submit_ns.get(instrument)
                {
                    let elapsed = now_ns.saturating_sub(prev_ns);
                    if elapsed < min_ns {
                        return Err(RiskRejectReason::Throttled {
                            instrument: instrument.clone(),
                            min_interval_ns: min_ns,
                            elapsed_ns: elapsed,
                        });
                    }
                }

                if !reducing {
                    let daily_pnl =
                        total_daily_pnl(ledger, currency, instrument, reference_price, marks)?;
                    if daily_pnl <= -self.limits.max_daily_loss {
                        return Err(RiskRejectReason::DailyLossExceeded {
                            daily_pnl,
                            limit: self.limits.max_daily_loss,
                        });
                    }
                }

                let notional = qty
                    .as_decimal()
                    .checked_mul(eval_px.as_decimal())
                    .and_then(|v| v.checked_mul(multiplier))
                    .ok_or_else(|| RiskRejectReason::InvalidOrder("notional overflow".into()))?;
                self.check_notional(
                    ledger,
                    instrument,
                    signed_order,
                    same_side_signed_qty,
                    notional,
                )?;

                let current_notional = cur_qty
                    .abs()
                    .checked_mul(eval_px.as_decimal())
                    .and_then(|v| v.checked_mul(multiplier))
                    .ok_or_else(|| {
                        RiskRejectReason::InvalidOrder("current notional overflow".into())
                    })?;
                let projected_notional = projected_qty
                    .abs()
                    .checked_mul(eval_px.as_decimal())
                    .and_then(|v| v.checked_mul(multiplier))
                    .ok_or_else(|| {
                        RiskRejectReason::InvalidOrder("projected notional overflow".into())
                    })?;

                let has_working = !working_signed_qty.is_zero();
                let weight_px = if has_working {
                    reference_price.unwrap_or(eval_px)
                } else {
                    eval_px
                };
                let working_current_notional = if has_working {
                    effective_cur_qty
                        .abs()
                        .checked_mul(weight_px.as_decimal())
                        .and_then(|v| v.checked_mul(multiplier))
                        .ok_or_else(|| {
                            RiskRejectReason::InvalidOrder(
                                "current working notional overflow".into(),
                            )
                        })?
                } else {
                    current_notional
                };
                let working_projected_notional = if has_working {
                    effective_projected_qty
                        .abs()
                        .checked_mul(weight_px.as_decimal())
                        .and_then(|v| v.checked_mul(multiplier))
                        .ok_or_else(|| {
                            RiskRejectReason::InvalidOrder(
                                "projected working notional overflow".into(),
                            )
                        })?
                } else {
                    projected_notional
                };
                let worst_projected_notional = projected_notional.max(working_projected_notional);

                // Always allow orders that strictly reduce gross exposure.
                if projected_notional > current_notional
                    || working_projected_notional > working_current_notional
                {
                    let equity = if marks.contains_key(instrument) {
                        ledger.equity(currency, marks)
                    } else {
                        let mut with_ref = marks.clone();
                        with_ref.insert(instrument.clone(), weight_px);
                        ledger.equity(currency, &with_ref)
                    }
                    .map_err(|e| RiskRejectReason::InvalidOrder(e.to_string()))?;

                    if equity <= Decimal::ZERO {
                        return Err(RiskRejectReason::PositionWeightExceeded {
                            projected_weight_pct: dec!(100),
                            limit_pct: self.limits.max_position_weight_pct,
                        });
                    }
                    let projected_weight_pct = worst_projected_notional
                        .checked_mul(dec!(100))
                        .and_then(|v| v.checked_div(equity))
                        .ok_or_else(|| {
                            RiskRejectReason::InvalidOrder("weight calculation overflow".into())
                        })?;
                    if projected_weight_pct > self.limits.max_position_weight_pct {
                        return Err(RiskRejectReason::PositionWeightExceeded {
                            projected_weight_pct,
                            limit_pct: self.limits.max_position_weight_pct,
                        });
                    }
                }

                self.last_submit_ns.insert(instrument.clone(), now_ns);
                Ok(())
            }
        }
    }

    /// Refuse to add risk while the kill switch is armed or the daily loss limit is hit.
    ///
    /// For an accepted order that is about to fill later. Orders that reduce a position are not
    /// checked here: the caller lets them through. Marks must cover every open position.
    pub fn check_halted(
        &self,
        instrument: &InstrumentId,
        currency: Currency,
        ledger: &PortfolioLedger,
        marks: &BTreeMap<InstrumentId, Price>,
    ) -> Result<(), RiskRejectReason> {
        if self.limits.kill_switch_armed {
            return Err(RiskRejectReason::KillSwitchArmed);
        }
        let daily_pnl = total_daily_pnl(ledger, currency, instrument, None, marks)?;
        if daily_pnl <= -self.limits.max_daily_loss {
            return Err(RiskRejectReason::DailyLossExceeded {
                daily_pnl,
                limit: self.limits.max_daily_loss,
            });
        }
        Ok(())
    }

    /// Evaluate an [`OrderIntent::Amend`] against the full effective resulting order by
    /// combining any unchanged fields from the existing resting order. `working_signed_qty` is the
    /// open quantity of the other orders on the same side of the instrument.
    #[allow(clippy::too_many_arguments)]
    pub fn check_amend(
        &mut self,
        intent: &OrderIntent,
        existing_side: Side,
        existing_qty: Qty,
        existing_order_type: OrderType,
        reference_price: Option<Price>,
        multiplier: Decimal,
        currency: Currency,
        ledger: &PortfolioLedger,
        marks: &BTreeMap<InstrumentId, Price>,
        working_signed_qty: Decimal,
        now_ns: i64,
    ) -> Result<(), RiskRejectReason> {
        intent
            .validate()
            .map_err(|e| RiskRejectReason::InvalidOrder(e.to_string()))?;
        let OrderIntent::Amend {
            client_order_id,
            instrument,
            new_qty,
            new_limit,
        } = intent
        else {
            return Err(RiskRejectReason::InvalidOrder(
                "check_amend requires OrderIntent::Amend".into(),
            ));
        };
        let effective_qty = new_qty.unwrap_or(existing_qty);
        let effective_order_type = effective_amend_order_type(existing_order_type, *new_limit);
        let effective = OrderIntent::Submit {
            client_order_id: client_order_id.clone(),
            instrument: instrument.clone(),
            side: existing_side,
            qty: effective_qty,
            order_type: effective_order_type,
            tif: TimeInForce::Gtc,
        };
        self.check_order_with_working(
            &effective,
            reference_price,
            multiplier,
            currency,
            ledger,
            marks,
            working_signed_qty,
            working_signed_qty,
            now_ns,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stockwise_types::{Fill, Money, Qty, Side, TimeInForce};

    fn base_limits() -> RiskLimits {
        RiskLimits {
            max_order_notional: dec!(10000),
            max_position_weight_pct: dec!(50),
            max_daily_loss: dec!(1000),
            kill_switch_armed: false,
        }
    }

    fn funded_ledger() -> PortfolioLedger {
        let mut ledger = PortfolioLedger::new();
        ledger
            .deposit(Money::new(dec!(20000), Currency::USD))
            .unwrap();
        ledger
    }

    fn market_buy(inst: &InstrumentId, qty: Decimal) -> OrderIntent {
        OrderIntent::Submit {
            client_order_id: "ord-1".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            qty: Qty::new(qty),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        }
    }

    #[test]
    fn risk_gate_enforces_kill_switch_but_allows_cancel() {
        let inst: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let mut limits = base_limits();
        limits.kill_switch_armed = true;
        let mut gate = RiskGate::new(limits);
        let ledger = funded_ledger();
        let marks = BTreeMap::new();

        let err = gate
            .check_order(
                &market_buy(&inst, dec!(10)),
                Some(Price::try_new(dec!(100)).unwrap()),
                dec!(1),
                Currency::USD,
                &ledger,
                &marks,
                1,
            )
            .unwrap_err();
        assert_eq!(err, RiskRejectReason::KillSwitchArmed);

        let cancel = OrderIntent::Cancel {
            client_order_id: "ord-1".into(),
            instrument: inst,
        };
        assert!(
            gate.check_order(&cancel, None, dec!(1), Currency::USD, &ledger, &marks, 2)
                .is_ok()
        );
    }

    #[test]
    fn risk_gate_rejects_missing_reference_price_on_market_order() {
        let inst: InstrumentId = "ALPACA:NVDA".parse().unwrap();
        let mut gate = RiskGate::new(base_limits());
        let err = gate
            .check_order(
                &market_buy(&inst, dec!(1)),
                None,
                dec!(1),
                Currency::USD,
                &funded_ledger(),
                &BTreeMap::new(),
                100,
            )
            .unwrap_err();
        assert_eq!(err, RiskRejectReason::MissingReferencePrice(inst));
    }

    #[test]
    fn risk_gate_enforces_allowlist_notional_weight_daily_loss_and_throttle() {
        let aapl: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let msft: InstrumentId = "ALPACA:MSFT".parse().unwrap();
        let px = Price::try_new(dec!(100)).unwrap();
        let mut marks = BTreeMap::new();
        marks.insert(aapl.clone(), px);

        let mut gate = RiskGate::new(base_limits())
            .with_allowlist([aapl.clone()])
            .with_min_order_interval_ns(1_000);
        let mut ledger = funded_ledger();

        // Allowlist rejection
        let err = gate
            .check_order(
                &market_buy(&msft, dec!(1)),
                Some(px),
                dec!(1),
                Currency::USD,
                &ledger,
                &marks,
                100,
            )
            .unwrap_err();
        assert_eq!(err, RiskRejectReason::SymbolNotAllowed(msft));

        // Notional rejection: 150 * 100 = 15,000 > 10,000
        let err = gate
            .check_order(
                &market_buy(&aapl, dec!(150)),
                Some(px),
                dec!(1),
                Currency::USD,
                &ledger,
                &marks,
                100,
            )
            .unwrap_err();
        assert!(matches!(
            err,
            RiskRejectReason::OrderNotionalExceeded { .. }
        ));

        // Approved order: 80 * 100 = 8,000 (40% of 20,000 equity)
        assert!(
            gate.check_order(
                &market_buy(&aapl, dec!(80)),
                Some(px),
                dec!(1),
                Currency::USD,
                &ledger,
                &marks,
                1_000,
            )
            .is_ok()
        );

        // Throttle rejection within 1,000 ns
        let err = gate
            .check_order(
                &market_buy(&aapl, dec!(10)),
                Some(px),
                dec!(1),
                Currency::USD,
                &ledger,
                &marks,
                1_500,
            )
            .unwrap_err();
        assert!(matches!(err, RiskRejectReason::Throttled { .. }));

        // Apply fill for 80 shares, then try adding 30 more (11,000 / 20,000 = 55% > 50%)
        ledger
            .apply_fill(
                &Fill {
                    client_order_id: "f1".into(),
                    venue_order_id: "v1".into(),
                    instrument: aapl.clone(),
                    side: Side::Buy,
                    fill_price: px,
                    fill_qty: Qty::new(dec!(80)),
                    fee: Money::zero(Currency::USD),
                    ts_ns: 1_000,
                },
                Currency::USD,
                dec!(1),
            )
            .unwrap();
        let err = gate
            .check_order(
                &market_buy(&aapl, dec!(30)),
                Some(px),
                dec!(1),
                Currency::USD,
                &ledger,
                &marks,
                3_000,
            )
            .unwrap_err();
        assert!(matches!(
            err,
            RiskRejectReason::PositionWeightExceeded { .. }
        ));

        // Simulate daily loss exceeding limit: sell 80 @ 85 => realized -1,200 <= -1,000
        ledger
            .apply_fill(
                &Fill {
                    client_order_id: "f2".into(),
                    venue_order_id: "v2".into(),
                    instrument: aapl.clone(),
                    side: Side::Sell,
                    fill_price: Price::try_new(dec!(85)).unwrap(),
                    fill_qty: Qty::new(dec!(80)),
                    fee: Money::zero(Currency::USD),
                    ts_ns: 3_500,
                },
                Currency::USD,
                dec!(1),
            )
            .unwrap();
        let err = gate
            .check_order(
                &market_buy(&aapl, dec!(1)),
                Some(px),
                dec!(1),
                Currency::USD,
                &ledger,
                &marks,
                5_000,
            )
            .unwrap_err();
        assert!(matches!(err, RiskRejectReason::DailyLossExceeded { .. }));
    }

    #[test]
    fn risk_gate_permits_strictly_reducing_orders_under_kill_switch_and_daily_loss() {
        let aapl: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let px = Price::try_new(dec!(100)).unwrap();
        let mut marks = BTreeMap::new();
        marks.insert(aapl.clone(), px);

        let mut ledger = funded_ledger();
        // Open long 10 @ 100
        ledger
            .apply_fill(
                &Fill {
                    client_order_id: "open-long".into(),
                    venue_order_id: "v1".into(),
                    instrument: aapl.clone(),
                    side: Side::Buy,
                    fill_price: px,
                    fill_qty: Qty::new(dec!(10)),
                    fee: Money::zero(Currency::USD),
                    ts_ns: 1,
                },
                Currency::USD,
                dec!(1),
            )
            .unwrap();

        // Arm kill switch
        let mut limits = base_limits();
        limits.kill_switch_armed = true;
        let mut gate = RiskGate::new(limits);

        // Partial sell (6) and exact close (10) are allowed
        let sell_partial = OrderIntent::Submit {
            client_order_id: "r1".into(),
            instrument: aapl.clone(),
            side: Side::Sell,
            qty: Qty::new(dec!(6)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };
        assert!(
            gate.check_order(
                &sell_partial,
                Some(px),
                dec!(1),
                Currency::USD,
                &ledger,
                &marks,
                2
            )
            .is_ok()
        );
        let sell_flat = OrderIntent::Submit {
            client_order_id: "r2".into(),
            instrument: aapl.clone(),
            side: Side::Sell,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };
        assert!(
            gate.check_order(
                &sell_flat,
                Some(px),
                dec!(1),
                Currency::USD,
                &ledger,
                &marks,
                3
            )
            .is_ok()
        );

        // Flipping past zero (sell 11) is rejected under kill switch
        let sell_flip = OrderIntent::Submit {
            client_order_id: "r3".into(),
            instrument: aapl.clone(),
            side: Side::Sell,
            qty: Qty::new(dec!(11)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };
        assert_eq!(
            gate.check_order(
                &sell_flip,
                Some(px),
                dec!(1),
                Currency::USD,
                &ledger,
                &marks,
                4
            )
            .unwrap_err(),
            RiskRejectReason::KillSwitchArmed
        );

        // Increasing long position is rejected under kill switch
        assert_eq!(
            gate.check_order(
                &market_buy(&aapl, dec!(1)),
                Some(px),
                dec!(1),
                Currency::USD,
                &ledger,
                &marks,
                5
            )
            .unwrap_err(),
            RiskRejectReason::KillSwitchArmed
        );

        // Test short reduction when daily loss is breached
        let mut short_ledger = funded_ledger();
        short_ledger
            .apply_fill(
                &Fill {
                    client_order_id: "open-short".into(),
                    venue_order_id: "vs1".into(),
                    instrument: aapl.clone(),
                    side: Side::Sell,
                    fill_price: px,
                    fill_qty: Qty::new(dec!(10)),
                    fee: Money::zero(Currency::USD),
                    ts_ns: 1,
                },
                Currency::USD,
                dec!(1),
            )
            .unwrap();
        // Unrealized loss on short at mark=210 => -1100 <= -1000 max_daily_loss
        let mut loss_marks = BTreeMap::new();
        let high_px = Price::try_new(dec!(210)).unwrap();
        loss_marks.insert(aapl.clone(), high_px);
        let mut active_gate = RiskGate::new(base_limits());
        // Increasing short is blocked by unrealized daily loss
        let sell_more = OrderIntent::Submit {
            client_order_id: "s-more".into(),
            instrument: aapl.clone(),
            side: Side::Sell,
            qty: Qty::new(dec!(1)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };
        assert!(matches!(
            active_gate
                .check_order(
                    &sell_more,
                    Some(high_px),
                    dec!(1),
                    Currency::USD,
                    &short_ledger,
                    &loss_marks,
                    10
                )
                .unwrap_err(),
            RiskRejectReason::DailyLossExceeded { .. }
        ));
        // Covering short (buy 10) is permitted
        assert!(
            active_gate
                .check_order(
                    &market_buy(&aapl, dec!(10)),
                    Some(high_px),
                    dec!(1),
                    Currency::USD,
                    &short_ledger,
                    &loss_marks,
                    11
                )
                .is_ok()
        );
    }

    #[test]
    fn risk_gate_check_amend_evaluates_full_effective_order() {
        let aapl: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let ledger = funded_ledger();
        let marks = BTreeMap::new();
        let mut limits = base_limits();
        limits.max_order_notional = dec!(1000);
        let mut gate = RiskGate::new(limits);

        // Existing order: buy 10 @ 90 (= 900 <= 1000).
        // Amend only limit price to 120 => effective notional 10 * 120 = 1200 > 1000 -> rejected!
        let amend_px = OrderIntent::Amend {
            client_order_id: "ord-1".into(),
            instrument: aapl.clone(),
            new_qty: None,
            new_limit: Some(Price::try_new(dec!(120)).unwrap()),
        };
        let err = gate
            .check_amend(
                &amend_px,
                Side::Buy,
                Qty::new(dec!(10)),
                OrderType::Limit {
                    price: Price::try_new(dec!(90)).unwrap(),
                },
                Some(Price::try_new(dec!(95)).unwrap()),
                dec!(1),
                Currency::USD,
                &ledger,
                &marks,
                Decimal::ZERO,
                1,
            )
            .unwrap_err();
        assert!(matches!(
            err,
            RiskRejectReason::OrderNotionalExceeded {
                notional,
                limit
            } if notional == dec!(1200) && limit == dec!(1000)
        ));

        // Amend only qty to 12 with existing limit 90 => 12 * 90 = 1080 > 1000 -> rejected!
        let amend_qty = OrderIntent::Amend {
            client_order_id: "ord-1".into(),
            instrument: aapl.clone(),
            new_qty: Some(Qty::new(dec!(12))),
            new_limit: None,
        };
        let err = gate
            .check_amend(
                &amend_qty,
                Side::Buy,
                Qty::new(dec!(10)),
                OrderType::Limit {
                    price: Price::try_new(dec!(90)).unwrap(),
                },
                Some(Price::try_new(dec!(50)).unwrap()),
                dec!(1),
                Currency::USD,
                &ledger,
                &marks,
                Decimal::ZERO,
                2,
            )
            .unwrap_err();
        assert!(matches!(
            err,
            RiskRejectReason::OrderNotionalExceeded {
                notional,
                limit
            } if notional == dec!(1080) && limit == dec!(1000)
        ));

        // Valid amend: qty 8 @ 90 = 720 <= 1000 -> ok
        let amend_ok = OrderIntent::Amend {
            client_order_id: "ord-1".into(),
            instrument: aapl,
            new_qty: Some(Qty::new(dec!(8))),
            new_limit: None,
        };
        assert!(
            gate.check_amend(
                &amend_ok,
                Side::Buy,
                Qty::new(dec!(10)),
                OrderType::Limit {
                    price: Price::try_new(dec!(90)).unwrap(),
                },
                Some(Price::try_new(dec!(95)).unwrap()),
                dec!(1),
                Currency::USD,
                &ledger,
                &marks,
                Decimal::ZERO,
                3
            )
            .is_ok()
        );
    }

    #[test]
    fn risk_gate_check_amend_preserves_stop_trigger_as_stop_limit() {
        let aapl: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let trigger = Price::try_new(dec!(100)).unwrap();
        let new_lim = Price::try_new(dec!(120)).unwrap();
        let ok_lim = Price::try_new(dec!(95)).unwrap();

        let eff = effective_amend_order_type(OrderType::Stop { trigger }, Some(new_lim));
        assert_eq!(
            eff,
            OrderType::StopLimit {
                trigger,
                limit: new_lim,
            }
        );

        let ledger = funded_ledger();
        let marks = BTreeMap::new();
        let mut limits = base_limits();
        limits.max_order_notional = dec!(1000);
        let mut gate = RiskGate::new(limits);

        let amend_over = OrderIntent::Amend {
            client_order_id: "stp-1".into(),
            instrument: aapl.clone(),
            new_qty: None,
            new_limit: Some(new_lim),
        };
        let err = gate
            .check_amend(
                &amend_over,
                Side::Buy,
                Qty::new(dec!(10)),
                OrderType::Stop { trigger },
                Some(Price::try_new(dec!(90)).unwrap()),
                dec!(1),
                Currency::USD,
                &ledger,
                &marks,
                Decimal::ZERO,
                1,
            )
            .unwrap_err();
        assert!(matches!(
            err,
            RiskRejectReason::OrderNotionalExceeded {
                notional,
                limit
            } if notional == dec!(1200) && limit == dec!(1000)
        ));

        let amend_ok = OrderIntent::Amend {
            client_order_id: "stp-1".into(),
            instrument: aapl,
            new_qty: None,
            new_limit: Some(ok_lim),
        };
        assert!(
            gate.check_amend(
                &amend_ok,
                Side::Buy,
                Qty::new(dec!(10)),
                OrderType::Stop { trigger },
                Some(Price::try_new(dec!(90)).unwrap()),
                dec!(1),
                Currency::USD,
                &ledger,
                &marks,
                Decimal::ZERO,
                2
            )
            .is_ok()
        );
    }

    #[test]
    fn risk_gate_allows_order_reducing_both_filled_and_working_exposure() {
        let mut ledger = PortfolioLedger::new();
        let aapl: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        ledger
            .deposit(Money::new(dec!(50_000), Currency::USD))
            .unwrap();
        ledger
            .apply_fill(
                &Fill {
                    client_order_id: "open-1".into(),
                    venue_order_id: "v-1".into(),
                    instrument: aapl.clone(),
                    side: Side::Buy,
                    fill_price: Price::try_new(dec!(100)).unwrap(),
                    fill_qty: Qty::new(dec!(200)),
                    fee: Money::new(Decimal::ZERO, Currency::USD),
                    ts_ns: 1,
                },
                Currency::USD,
                dec!(1),
            )
            .unwrap();
        // Long 200 filled, working Buy 100 (effective = 300). Max position weight 50%.
        // Sell 50 reduces filled 200 -> 150 and effective 300 -> 250; must be allowed.
        let mut limits = base_limits();
        limits.max_order_notional = dec!(50_000);
        limits.max_position_weight_pct = dec!(50);
        let mut gate = RiskGate::new(limits);
        let marks = BTreeMap::from([(aapl.clone(), Price::try_new(dec!(100)).unwrap())]);
        let sell = OrderIntent::Submit {
            client_order_id: "reduce-1".into(),
            instrument: aapl,
            side: Side::Sell,
            qty: Qty::new(dec!(50)),
            order_type: OrderType::Market,
            tif: TimeInForce::Day,
        };
        assert!(
            gate.check_order_with_working(
                &sell,
                Some(Price::try_new(dec!(100)).unwrap()),
                dec!(1),
                Currency::USD,
                &ledger,
                &marks,
                dec!(100),
                Decimal::ZERO,
                2,
            )
            .is_ok()
        );
    }

    /// Check a 100-priced market order against a 10,000 limit, with `held` units and `waiting`
    /// signed units already on the order's side.
    fn oversized(held: Decimal, side: Side, qty: Decimal, waiting: Decimal) -> bool {
        let inst: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let px = Price::try_new(dec!(100)).unwrap();
        let mut ledger = funded_ledger();
        ledger
            .deposit(Money::new(dec!(1000000), Currency::USD))
            .unwrap();
        if !held.is_zero() {
            let fill = Fill {
                client_order_id: "seed".into(),
                venue_order_id: "seed".into(),
                instrument: inst.clone(),
                side: if held > Decimal::ZERO {
                    Side::Buy
                } else {
                    Side::Sell
                },
                fill_price: px,
                fill_qty: Qty::new(held.abs()),
                fee: Money::zero(Currency::USD),
                ts_ns: 1,
            };
            ledger.apply_fill(&fill, Currency::USD, dec!(1)).unwrap();
        }
        let order = OrderIntent::Submit {
            client_order_id: "o".into(),
            instrument: inst.clone(),
            side,
            qty: Qty::new(qty),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };
        let checked = RiskGate::new(base_limits()).check_order_with_working(
            &order,
            Some(px),
            dec!(1),
            Currency::USD,
            &ledger,
            &BTreeMap::from([(inst, px)]),
            waiting,
            waiting,
            2,
        );
        match checked {
            Ok(()) => false,
            Err(RiskRejectReason::OrderNotionalExceeded { .. }) => true,
            Err(other) => panic!("unexpected refusal: {other}"),
        }
    }

    #[test]
    fn only_orders_that_reduce_a_position_may_exceed_the_order_limit() {
        use Side::{Buy, Sell};
        let none = Decimal::ZERO;
        for (held, side, qty, waiting, refused) in [
            (dec!(200), Sell, dec!(200), none, false),
            (dec!(-200), Buy, dec!(200), none, false),
            (dec!(200), Sell, dec!(150), none, false),
            // Entries, and adding to a position.
            (none, Buy, dec!(101), none, true),
            (none, Sell, dec!(101), none, true),
            (dec!(200), Buy, dec!(101), none, true),
            // More than is held, which would reverse the position.
            (dec!(200), Sell, dec!(201), none, true),
            (dec!(-200), Buy, dec!(201), none, true),
            // A waiting exit already covers all or part of the position.
            (dec!(200), Sell, dec!(200), dec!(-200), true),
            (dec!(-200), Buy, dec!(200), dec!(200), true),
            (dec!(300), Sell, dec!(150), dec!(-150), false),
            (dec!(300), Sell, dec!(150), dec!(-151), true),
        ] {
            assert_eq!(
                oversized(held, side, qty, waiting),
                refused,
                "held {held}, {side:?} {qty}, waiting {waiting}"
            );
        }
    }
}
