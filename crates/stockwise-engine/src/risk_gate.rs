//! Deterministic pre-trade `RiskGate` enforcing kill switch, notional, weight,
//! daily loss, allowlist, and order throttling limits.

use crate::error::RiskRejectReason;
use crate::ledger::PortfolioLedger;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::{BTreeMap, BTreeSet};
use stockwise_types::{Currency, InstrumentId, OrderIntent, OrderType, Price, RiskLimits};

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
    /// - `Market` submit intents require `reference_price: Some(_)` and never bypass checks.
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
                if self.limits.kill_switch_armed {
                    return Err(RiskRejectReason::KillSwitchArmed);
                }
                if let Some(allow) = &self.symbol_allowlist
                    && !allow.contains(instrument)
                {
                    return Err(RiskRejectReason::SymbolNotAllowed(instrument.clone()));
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
                if self.limits.kill_switch_armed {
                    return Err(RiskRejectReason::KillSwitchArmed);
                }
                if let Some(allow) = &self.symbol_allowlist
                    && !allow.contains(instrument)
                {
                    return Err(RiskRejectReason::SymbolNotAllowed(instrument.clone()));
                }

                let eval_px = match order_type {
                    OrderType::Market => reference_price.ok_or_else(|| {
                        RiskRejectReason::MissingReferencePrice(instrument.clone())
                    })?,
                    OrderType::Limit { price } => *price,
                    OrderType::Stop { trigger } => *trigger,
                    OrderType::StopLimit { limit, .. } => *limit,
                };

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

                let daily_pnl = ledger.daily_pnl(currency);
                if daily_pnl <= -self.limits.max_daily_loss {
                    return Err(RiskRejectReason::DailyLossExceeded {
                        daily_pnl,
                        limit: self.limits.max_daily_loss,
                    });
                }

                let notional = qty
                    .as_decimal()
                    .checked_mul(eval_px.as_decimal())
                    .and_then(|v| v.checked_mul(multiplier))
                    .ok_or_else(|| RiskRejectReason::InvalidOrder("notional overflow".into()))?;
                if notional > self.limits.max_order_notional {
                    return Err(RiskRejectReason::OrderNotionalExceeded {
                        notional,
                        limit: self.limits.max_order_notional,
                    });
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

                // Always allow orders that strictly reduce gross exposure.
                if projected_notional > current_notional {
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
                            limit_pct: self.limits.max_position_weight_pct,
                        });
                    }
                    let projected_weight_pct = projected_notional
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
}
