//! Safety-gated `LiveBackplane` bridging any [`LiveOrderRouter`] with mandatory
//! dual confirmation, pre-trade [`RiskGate`], ledger reconciliation, and emergency cancel-all.

use crate::error::{EngineError, RiskRejectReason};
use crate::ledger::PortfolioLedger;
use crate::risk_gate::{RiskGate, only_reduces};
use crate::today::{PriceDate, TradingDay, utc_day_index};
use async_trait::async_trait;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use stockwise_types::{
    Currency, ExecutionEvent, InstrumentId, Money, OrderIntent, Position, Price, RiskLimits, Side,
};

/// Explicit dual confirmation required before live order routing can be constructed or invoked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveConfirmation {
    /// First confirmation flag (`--live`).
    pub live: bool,
    /// Second explicit confirmation flag (`--yes-live`).
    pub yes_live: bool,
}

impl LiveConfirmation {
    /// Returns `true` strictly when both `live` and `yes_live` are `true`.
    #[must_use]
    pub const fn is_confirmed(self) -> bool {
        self.live && self.yes_live
    }
}

/// Async venue routing abstraction bridged by `src/cli` onto `stockwise_venues::ExecutionVenue`.
#[async_trait]
pub trait LiveOrderRouter: Send + Sync {
    /// Static venue identifier.
    fn venue_id(&self) -> &str;

    /// Submit a validated [`OrderIntent`] to the remote venue.
    async fn submit(&self, intent: &OrderIntent) -> Result<ExecutionEvent, EngineError>;

    /// Cancel an active order by `client_order_id` and `instrument`.
    async fn cancel(
        &self,
        client_order_id: &str,
        instrument: &InstrumentId,
    ) -> Result<ExecutionEvent, EngineError>;

    /// Fetch authoritative open positions from the venue for reconciliation.
    async fn positions(&self) -> Result<Vec<Position>, EngineError>;

    /// Fetch authoritative cash balances from the venue for reconciliation.
    async fn balances(&self) -> Result<Vec<Money>, EngineError>;
}

/// Safety-gated live execution backplane enforcing confirmation, risk gate, and reconciliation.
pub struct LiveBackplane<R: LiveOrderRouter> {
    router: R,
    confirmation: LiveConfirmation,
    risk_gate: RiskGate,
    ledger: PortfolioLedger,
    open_orders: BTreeMap<String, (InstrumentId, Side, Decimal)>,
    today: TradingDay,
    /// Today's result as the venue sees it.
    venue_result: Option<Money>,
}

impl<R: LiveOrderRouter> LiveBackplane<R> {
    /// Construct a [`LiveBackplane`], failing immediately with [`EngineError::LiveNotConfirmed`]
    /// unless both `confirmation.live` and `confirmation.yes_live` are `true`.
    pub fn new(
        router: R,
        confirmation: LiveConfirmation,
        risk_limits: RiskLimits,
    ) -> Result<Self, EngineError> {
        risk_limits.validate()?;
        Self::with_risk_gate(router, confirmation, RiskGate::new(risk_limits))
    }

    /// Construct a [`LiveBackplane`] with a pre-configured [`RiskGate`].
    pub fn with_risk_gate(
        router: R,
        confirmation: LiveConfirmation,
        risk_gate: RiskGate,
    ) -> Result<Self, EngineError> {
        if !confirmation.is_confirmed() {
            return Err(EngineError::LiveNotConfirmed);
        }
        Ok(Self {
            router,
            confirmation,
            risk_gate,
            ledger: PortfolioLedger::new(),
            open_orders: BTreeMap::new(),
            today: TradingDay::default(),
            venue_result: None,
        })
    }

    /// Return the connected venue identifier.
    #[must_use]
    pub fn venue_id(&self) -> &str {
        self.router.venue_id()
    }

    /// Read-only access to the reconciled [`PortfolioLedger`].
    #[must_use]
    pub const fn ledger(&self) -> &PortfolioLedger {
        &self.ledger
    }

    /// Read-only access to the active [`RiskGate`].
    #[must_use]
    pub const fn risk_gate(&self) -> &RiskGate {
        &self.risk_gate
    }

    /// Mutable access to the active [`RiskGate`] (e.g. to arm the kill switch).
    pub const fn risk_gate_mut(&mut self) -> &mut RiskGate {
        &mut self.risk_gate
    }

    /// Number of currently tracked open orders eligible for [`Self::emergency_cancel_all`].
    #[must_use]
    pub fn open_order_count(&self) -> usize {
        self.open_orders.len()
    }

    /// Count an order that was already open at the venue. `remaining` is what has not filled yet.
    pub fn track_open_order(
        &mut self,
        client_order_id: String,
        instrument: InstrumentId,
        side: Side,
        remaining: Decimal,
    ) {
        self.open_orders
            .insert(client_order_id, (instrument, side, remaining));
    }

    /// Hold the daily loss limit to what the venue says about today as well. The worse of this and
    /// the result worked out here counts, because this backplane does not know what was sold before
    /// it was made.
    pub fn set_venue_result(&mut self, today: Money) {
        self.venue_result = Some(today);
    }

    /// Whether [`Self::submit_order`] would send `intent` now. Sends nothing.
    pub fn check_order(
        &mut self,
        intent: &OrderIntent,
        reference_price: Option<Price>,
        currency: Currency,
        multiplier: Decimal,
        marks: &BTreeMap<InstrumentId, Price>,
        now_ns: i64,
    ) -> Result<(), EngineError> {
        if !self.confirmation.is_confirmed() {
            return Err(EngineError::LiveNotConfirmed);
        }
        let day = utc_day_index(now_ns);
        self.today.start(&mut self.ledger, day);
        let own = reference_price.map(|price| (intent.instrument(), price));
        for (instrument, price) in marks.iter().map(|(i, p)| (i, *p)).chain(own) {
            self.today
                .see(&mut self.ledger, instrument, price, PriceDate::unknown(day));
        }
        let working = |instrument: &InstrumentId, only: Option<Side>| {
            let mut sum = Decimal::ZERO;
            for (inst, ord_side, rem) in self.open_orders.values() {
                if inst == instrument && only.is_none_or(|side| side == *ord_side) {
                    let signed = ord_side
                        .sign()
                        .checked_mul(*rem)
                        .ok_or(EngineError::Overflow("working signed order qty"))?;
                    sum = sum
                        .checked_add(signed)
                        .ok_or(EngineError::Overflow("working signed exposure"))?;
                }
            }
            Ok::<_, EngineError>(sum)
        };
        let (working_signed_qty, same_side_signed_qty) = match intent {
            OrderIntent::Submit {
                instrument, side, ..
            } => (
                working(instrument, None)?,
                working(instrument, Some(*side))?,
            ),
            _ => (Decimal::ZERO, Decimal::ZERO),
        };

        let mut checked = self.risk_gate.check_order_with_working(
            intent,
            reference_price,
            multiplier,
            currency,
            &self.ledger,
            marks,
            working_signed_qty,
            same_side_signed_qty,
            now_ns,
        );
        // An amend does not say which way its order trades, so the gate holds every one to the
        // limit, as its last check. The order itself is known here.
        if let (
            OrderIntent::Amend {
                client_order_id,
                new_qty: Some(qty),
                ..
            },
            Err(RiskRejectReason::OrderNotionalExceeded { notional, .. }),
        ) = (intent, &checked)
            && let Some((instrument, side, rem)) = self.open_orders.get(client_order_id)
        {
            checked = self.risk_gate.check_notional(
                &self.ledger,
                instrument,
                side.sign() * qty.as_decimal(),
                working(instrument, Some(*side))? - side.sign() * *rem,
                *notional,
            );
        }
        // The loss of the day the clock was on before is no longer known here.
        if self.today.day > Some(day) && checked.is_ok() {
            let reduces = match intent {
                OrderIntent::Cancel { .. } => true,
                OrderIntent::Amend { .. } => false,
                OrderIntent::Submit {
                    instrument,
                    side,
                    qty,
                    ..
                } => only_reduces(
                    &self.ledger,
                    instrument,
                    side.sign() * qty.as_decimal(),
                    same_side_signed_qty,
                ),
            };
            if !reduces {
                checked = Err(RiskRejectReason::InvalidOrder(
                    "the clock went back to an earlier day, so today's loss is not known; only \
                     orders that reduce a position are accepted"
                        .into(),
                ));
            }
        }
        if let (
            Ok(()),
            OrderIntent::Submit {
                instrument,
                side,
                qty,
                ..
            },
            Some(today),
        ) = (&checked, intent, self.venue_result)
            && today.currency == currency
            && today.amount <= -self.risk_gate.limits().max_daily_loss
            && !only_reduces(
                &self.ledger,
                instrument,
                side.sign() * qty.as_decimal(),
                same_side_signed_qty,
            )
        {
            checked = Err(RiskRejectReason::DailyLossExceeded {
                daily_pnl: today.amount,
                limit: self.risk_gate.limits().max_daily_loss,
                unsure: Vec::new(),
            });
        }
        checked.map_err(|reason| EngineError::RiskRejected {
            client_order_id: intent.client_order_id().to_string(),
            reason,
        })
    }

    /// Validate `intent` through [`RiskGate`] (with mandatory `reference_price` for market orders),
    /// route to the live venue, and reconcile the resulting [`ExecutionEvent`] into [`PortfolioLedger`].
    ///
    /// The daily loss limit counts from the start of the UTC day at `now_ns`. The venue does not say
    /// what a holding was worth then, and the prices given here have no date, so a holding from
    /// before today counts from its cost, or from an older price if that is worse, and only if that
    /// is a loss.
    ///
    /// What was realised today is known only to this backplane. After a restart it starts from zero.
    pub async fn submit_order(
        &mut self,
        intent: &OrderIntent,
        reference_price: Option<Price>,
        currency: Currency,
        multiplier: Decimal,
        marks: &BTreeMap<InstrumentId, Price>,
        now_ns: i64,
    ) -> Result<ExecutionEvent, EngineError> {
        self.check_order(intent, reference_price, currency, multiplier, marks, now_ns)?;
        let exec = self.router.submit(intent).await?;
        match (intent, &exec) {
            (
                OrderIntent::Submit {
                    instrument,
                    side,
                    qty,
                    ..
                },
                ExecutionEvent::Accepted {
                    client_order_id, ..
                },
            ) => {
                self.open_orders.insert(
                    client_order_id.clone(),
                    (instrument.clone(), *side, qty.as_decimal()),
                );
            }
            (OrderIntent::Submit { side, qty, .. }, ExecutionEvent::Filled(fill)) => {
                let prev_rem = self
                    .open_orders
                    .get(&fill.client_order_id)
                    .map_or(qty.as_decimal(), |(_, _, rem)| *rem);
                let next_rem = prev_rem
                    .checked_sub(fill.fill_qty.as_decimal())
                    .unwrap_or(Decimal::ZERO);
                if next_rem > Decimal::ZERO {
                    self.open_orders.insert(
                        fill.client_order_id.clone(),
                        (fill.instrument.clone(), *side, next_rem),
                    );
                } else {
                    self.open_orders.remove(&fill.client_order_id);
                }
                self.ledger.apply_fill(fill, currency, multiplier)?;
            }
            (
                OrderIntent::Submit { .. },
                ExecutionEvent::Cancelled { client_order_id }
                | ExecutionEvent::Rejected {
                    client_order_id, ..
                },
            ) => {
                self.open_orders.remove(client_order_id);
            }
            (
                OrderIntent::Amend { new_qty, .. },
                ExecutionEvent::Accepted {
                    client_order_id, ..
                },
            ) => {
                if let Some(q) = new_qty
                    && let Some((_, _, rem)) = self.open_orders.get_mut(client_order_id)
                {
                    *rem = q.as_decimal();
                }
            }
            (OrderIntent::Cancel { .. }, ExecutionEvent::Accepted { .. }) => {
                // Keep existing open order tracked until venue confirms cancellation.
            }
            (
                OrderIntent::Cancel { .. } | OrderIntent::Amend { .. },
                ExecutionEvent::Filled(fill),
            ) => {
                if let Some((_, _, rem)) = self.open_orders.get_mut(&fill.client_order_id) {
                    *rem = rem
                        .checked_sub(fill.fill_qty.as_decimal())
                        .unwrap_or(Decimal::ZERO);
                    if *rem <= Decimal::ZERO {
                        self.open_orders.remove(&fill.client_order_id);
                    }
                }
                self.ledger.apply_fill(fill, currency, multiplier)?;
            }
            (
                OrderIntent::Cancel { .. } | OrderIntent::Amend { .. },
                ExecutionEvent::Cancelled { client_order_id },
            ) => {
                self.open_orders.remove(client_order_id);
            }
            (
                OrderIntent::Cancel { .. } | OrderIntent::Amend { .. },
                ExecutionEvent::Rejected { .. },
            ) => {
                // Rejected cancel/amend leaves the original order open at the venue.
            }
        }
        Ok(exec)
    }

    /// Refresh authoritative cash balances from the venue into [`PortfolioLedger`].
    pub async fn reconcile_balances(&mut self) -> Result<Vec<Money>, EngineError> {
        let balances = self.router.balances().await?;
        for bal in &balances {
            self.ledger.set_cash(*bal);
        }
        Ok(balances)
    }

    /// Refresh authoritative open positions from the venue into [`PortfolioLedger`].
    pub async fn reconcile_positions(&mut self) -> Result<Vec<Position>, EngineError> {
        let positions = self.router.positions().await?;
        let seen = &self.today.seen;
        self.ledger
            .set_positions(&positions, |i| seen.get(i).map(|s| s.price))?;
        Ok(positions)
    }

    /// Arm the kill switch and send cancellation requests for every tracked open order.
    ///
    /// Continues sweeping all remaining open orders even when individual cancellations fail,
    /// returning an error summarizing every failed cancellation.
    pub async fn emergency_cancel_all(&mut self) -> Result<Vec<ExecutionEvent>, EngineError> {
        self.risk_gate.set_kill_switch(true);
        let pending: Vec<(String, InstrumentId)> = self
            .open_orders
            .iter()
            .map(|(cid, (inst, _, _))| (cid.clone(), inst.clone()))
            .collect();
        let mut results = Vec::with_capacity(pending.len());
        let mut errors = Vec::new();
        for (cid, inst) in pending {
            match self.router.cancel(&cid, &inst).await {
                Ok(ev) => {
                    if matches!(ev, ExecutionEvent::Cancelled { .. }) {
                        self.open_orders.remove(&cid);
                    }
                    results.push(ev);
                }
                Err(err) => {
                    errors.push(format!("{cid}: {err}"));
                }
            }
        }
        if errors.is_empty() {
            Ok(results)
        } else {
            Err(EngineError::VenueError(format!(
                "emergency_cancel_all failed for {} of {} order(s): {}",
                errors.len(),
                results.len() + errors.len(),
                errors.join("; ")
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use std::sync::{Arc, Mutex};
    use stockwise_types::{Fill, OrderType, Qty, TimeInForce};

    #[derive(Clone, Default)]
    struct MockRouter {
        submitted: Arc<Mutex<Vec<OrderIntent>>>,
        cancelled: Arc<Mutex<Vec<String>>>,
        accept_only: bool,
    }

    #[async_trait]
    impl LiveOrderRouter for MockRouter {
        fn venue_id(&self) -> &str {
            "mock-live"
        }

        async fn submit(&self, intent: &OrderIntent) -> Result<ExecutionEvent, EngineError> {
            self.submitted.lock().unwrap().push(intent.clone());
            if self.accept_only {
                return Ok(ExecutionEvent::Accepted {
                    client_order_id: intent.client_order_id().to_string(),
                    venue_order_id: "lv-1".into(),
                });
            }
            let OrderIntent::Submit {
                client_order_id,
                instrument,
                side,
                qty,
                ..
            } = intent
            else {
                return Ok(ExecutionEvent::Cancelled {
                    client_order_id: intent.client_order_id().to_string(),
                });
            };
            Ok(ExecutionEvent::Filled(Fill {
                client_order_id: client_order_id.clone(),
                venue_order_id: "lv-fill-1".into(),
                instrument: instrument.clone(),
                side: *side,
                fill_price: Price::try_new(dec!(100)).unwrap(),
                fill_qty: *qty,
                fee: Money::new(dec!(1.00), Currency::USD),
                ts_ns: 10,
            }))
        }

        async fn cancel(
            &self,
            client_order_id: &str,
            _instrument: &InstrumentId,
        ) -> Result<ExecutionEvent, EngineError> {
            self.cancelled
                .lock()
                .unwrap()
                .push(client_order_id.to_string());
            Ok(ExecutionEvent::Cancelled {
                client_order_id: client_order_id.to_string(),
            })
        }

        async fn positions(&self) -> Result<Vec<Position>, EngineError> {
            Ok(Vec::new())
        }

        async fn balances(&self) -> Result<Vec<Money>, EngineError> {
            Ok(vec![Money::new(dec!(50000), Currency::USD)])
        }
    }

    fn base_limits() -> RiskLimits {
        RiskLimits {
            max_order_notional: dec!(10000),
            max_position_weight_pct: dec!(50),
            max_daily_loss: dec!(2000),
            kill_switch_armed: false,
        }
    }

    fn block_on_simple<F: std::future::Future>(fut: F) -> F::Output {
        use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
        unsafe fn noop(_: *const ()) {}
        unsafe fn clone(p: *const ()) -> RawWaker {
            RawWaker::new(p, &VTABLE)
        }
        static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
        let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) };
        let mut cx = Context::from_waker(&waker);
        let mut pinned = std::pin::pin!(fut);
        match pinned.as_mut().poll(&mut cx) {
            Poll::Ready(val) => val,
            Poll::Pending => panic!("mock router future should resolve synchronously"),
        }
    }

    #[test]
    fn live_backplane_blocks_without_dual_confirmation() {
        let cases = [
            LiveConfirmation {
                live: false,
                yes_live: false,
            },
            LiveConfirmation {
                live: true,
                yes_live: false,
            },
            LiveConfirmation {
                live: false,
                yes_live: true,
            },
        ];
        for conf in cases {
            let res = LiveBackplane::new(MockRouter::default(), conf, base_limits());
            assert!(matches!(res, Err(EngineError::LiveNotConfirmed)));
        }
    }

    #[test]
    fn live_backplane_gates_risk_reconciles_fills_and_emergency_cancels() {
        let router = MockRouter::default();
        let conf = LiveConfirmation {
            live: true,
            yes_live: true,
        };
        let mut live = LiveBackplane::new(router.clone(), conf, base_limits()).unwrap();
        block_on_simple(live.reconcile_balances()).unwrap();
        assert_eq!(
            live.ledger().cash_balance(Currency::USD).amount,
            dec!(50000)
        );

        let inst: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let buy = OrderIntent::Submit {
            client_order_id: "l-1".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(50)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };

        // Missing reference price on market order must be rejected before touching router.
        let err = block_on_simple(live.submit_order(
            &buy,
            None,
            Currency::USD,
            dec!(1),
            &BTreeMap::new(),
            1,
        ))
        .unwrap_err();
        assert!(matches!(
            err,
            EngineError::RiskRejected {
                reason: RiskRejectReason::MissingReferencePrice(_),
                ..
            }
        ));
        assert!(router.submitted.lock().unwrap().is_empty());

        // Valid order passes RiskGate, routes to mock venue, and reconciles fill into ledger.
        let exec = block_on_simple(live.submit_order(
            &buy,
            Some(Price::try_new(dec!(100)).unwrap()),
            Currency::USD,
            dec!(1),
            &BTreeMap::new(),
            2,
        ))
        .unwrap();
        assert!(matches!(exec, ExecutionEvent::Filled(_)));
        assert_eq!(live.ledger().position(&inst).unwrap().net_qty(), dec!(50));
        assert_eq!(
            live.ledger().cash_balance(Currency::USD).amount,
            dec!(44999)
        );

        // Open order tracked & cancelled via emergency_cancel_all
        let accept_router = MockRouter {
            accept_only: true,
            ..MockRouter::default()
        };
        let mut live2 = LiveBackplane::new(accept_router.clone(), conf, base_limits()).unwrap();
        block_on_simple(live2.reconcile_balances()).unwrap();
        let lim = OrderIntent::Submit {
            client_order_id: "l-lim".into(),
            instrument: inst,
            side: Side::Buy,
            qty: Qty::new(dec!(5)),
            order_type: OrderType::Limit {
                price: Price::try_new(dec!(100)).unwrap(),
            },
            tif: TimeInForce::Gtc,
        };
        block_on_simple(live2.submit_order(
            &lim,
            Some(Price::try_new(dec!(100)).unwrap()),
            Currency::USD,
            dec!(1),
            &BTreeMap::new(),
            3,
        ))
        .unwrap();
        assert_eq!(live2.open_order_count(), 1);
        let cancelled = block_on_simple(live2.emergency_cancel_all()).unwrap();
        assert_eq!(cancelled.len(), 1);
        assert_eq!(live2.open_order_count(), 0);
        assert!(live2.risk_gate().limits().kill_switch_armed);
        assert_eq!(*accept_router.cancelled.lock().unwrap(), vec!["l-lim"]);
    }

    #[test]
    fn live_backplane_tracks_partial_fills_and_keeps_orders_on_rejected_cancel_or_amend() {
        #[derive(Clone, Default)]
        struct ScriptedRouter {
            next_submit: Arc<Mutex<Option<ExecutionEvent>>>,
            cancel_result: Arc<Mutex<Option<Result<ExecutionEvent, EngineError>>>>,
            cancelled: Arc<Mutex<Vec<String>>>,
            fail_cancel_id: Option<String>,
        }

        #[async_trait]
        impl LiveOrderRouter for ScriptedRouter {
            fn venue_id(&self) -> &str {
                "scripted-live"
            }

            async fn submit(&self, intent: &OrderIntent) -> Result<ExecutionEvent, EngineError> {
                Ok(self
                    .next_submit
                    .lock()
                    .unwrap()
                    .take()
                    .unwrap_or(ExecutionEvent::Accepted {
                        client_order_id: intent.client_order_id().to_string(),
                        venue_order_id: "sv-1".into(),
                    }))
            }

            async fn cancel(
                &self,
                client_order_id: &str,
                _instrument: &InstrumentId,
            ) -> Result<ExecutionEvent, EngineError> {
                self.cancelled
                    .lock()
                    .unwrap()
                    .push(client_order_id.to_string());
                if self.fail_cancel_id.as_deref() == Some(client_order_id) {
                    return Err(EngineError::VenueError("network timeout".into()));
                }
                if let Some(res) = self.cancel_result.lock().unwrap().take() {
                    return res;
                }
                Ok(ExecutionEvent::Cancelled {
                    client_order_id: client_order_id.to_string(),
                })
            }

            async fn positions(&self) -> Result<Vec<Position>, EngineError> {
                Ok(Vec::new())
            }

            async fn balances(&self) -> Result<Vec<Money>, EngineError> {
                Ok(vec![Money::new(dec!(50000), Currency::USD)])
            }
        }

        let conf = LiveConfirmation {
            live: true,
            yes_live: true,
        };
        let inst: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let px = Price::try_new(dec!(100)).unwrap();

        // 1. Partial fills keep order open until remaining <= 0.
        let router = ScriptedRouter::default();
        let mut live = LiveBackplane::new(router.clone(), conf, base_limits()).unwrap();
        block_on_simple(live.reconcile_balances()).unwrap();
        let submit = OrderIntent::Submit {
            client_order_id: "p-1".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Limit { price: px },
            tif: TimeInForce::Gtc,
        };
        *router.next_submit.lock().unwrap() = Some(ExecutionEvent::Filled(Fill {
            client_order_id: "p-1".into(),
            venue_order_id: "sv-1".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            fill_price: px,
            fill_qty: Qty::new(dec!(4)),
            fee: Money::zero(Currency::USD),
            ts_ns: 1,
        }));
        block_on_simple(live.submit_order(
            &submit,
            Some(px),
            Currency::USD,
            dec!(1),
            &BTreeMap::new(),
            1,
        ))
        .unwrap();
        assert_eq!(live.open_order_count(), 1);
        assert_eq!(live.open_orders.get("p-1").unwrap().2, dec!(6));

        // 2. Rejected cancel and rejected amend keep the order tracked.
        let cancel_intent = OrderIntent::Cancel {
            client_order_id: "p-1".into(),
            instrument: inst.clone(),
        };
        *router.next_submit.lock().unwrap() = Some(ExecutionEvent::Rejected {
            client_order_id: "p-1".into(),
            reason: "too late to cancel".into(),
        });
        block_on_simple(live.submit_order(
            &cancel_intent,
            Some(px),
            Currency::USD,
            dec!(1),
            &BTreeMap::new(),
            2,
        ))
        .unwrap();
        assert_eq!(live.open_order_count(), 1);

        let amend_intent = OrderIntent::Amend {
            client_order_id: "p-1".into(),
            instrument: inst.clone(),
            new_qty: Some(Qty::new(dec!(8))),
            new_limit: None,
        };
        *router.next_submit.lock().unwrap() = Some(ExecutionEvent::Rejected {
            client_order_id: "p-1".into(),
            reason: "amend rejected".into(),
        });
        block_on_simple(live.submit_order(
            &amend_intent,
            Some(px),
            Currency::USD,
            dec!(1),
            &BTreeMap::new(),
            3,
        ))
        .unwrap();
        assert_eq!(live.open_order_count(), 1);
        assert_eq!(live.open_orders.get("p-1").unwrap().2, dec!(6));

        // Remaining fill closes out the tracked open order.
        *router.next_submit.lock().unwrap() = Some(ExecutionEvent::Filled(Fill {
            client_order_id: "p-1".into(),
            venue_order_id: "sv-1".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            fill_price: px,
            fill_qty: Qty::new(dec!(6)),
            fee: Money::zero(Currency::USD),
            ts_ns: 4,
        }));
        block_on_simple(live.submit_order(
            &submit,
            Some(px),
            Currency::USD,
            dec!(1),
            &BTreeMap::new(),
            4,
        ))
        .unwrap();
        assert_eq!(live.open_order_count(), 0);

        // 3. emergency_cancel_all sweeps every remaining order even when one fails.
        let sweep_router = ScriptedRouter {
            fail_cancel_id: Some("a-fail".into()),
            ..ScriptedRouter::default()
        };
        let mut live_sweep = LiveBackplane::new(sweep_router.clone(), conf, base_limits()).unwrap();
        block_on_simple(live_sweep.reconcile_balances()).unwrap();
        for cid in ["a-fail", "b-ok", "c-ok"] {
            let ord = OrderIntent::Submit {
                client_order_id: cid.into(),
                instrument: inst.clone(),
                side: Side::Buy,
                qty: Qty::new(dec!(2)),
                order_type: OrderType::Limit { price: px },
                tif: TimeInForce::Gtc,
            };
            block_on_simple(live_sweep.submit_order(
                &ord,
                Some(px),
                Currency::USD,
                dec!(1),
                &BTreeMap::new(),
                10,
            ))
            .unwrap();
        }
        assert_eq!(live_sweep.open_order_count(), 3);
        let err = block_on_simple(live_sweep.emergency_cancel_all()).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("a-fail"), "unexpected error: {msg}");
        assert!(live_sweep.risk_gate().limits().kill_switch_armed);
        assert_eq!(
            *sweep_router.cancelled.lock().unwrap(),
            vec!["a-fail", "b-ok", "c-ok"]
        );
        assert_eq!(live_sweep.open_order_count(), 1);
        assert!(live_sweep.open_orders.contains_key("a-fail"));
    }

    #[test]
    fn live_backplane_counts_working_orders_for_reducing_and_weight_checks() {
        let conf = LiveConfirmation {
            live: true,
            yes_live: true,
        };
        let inst: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let px = Price::try_new(dec!(100)).unwrap();
        let mut marks = BTreeMap::new();
        marks.insert(inst.clone(), px);

        // 1. Two individually reducing sells cannot collectively flip past zero under kill switch.
        let router = MockRouter {
            accept_only: true,
            ..MockRouter::default()
        };
        let mut live = LiveBackplane::new(router.clone(), conf, base_limits()).unwrap();
        block_on_simple(live.reconcile_balances()).unwrap();
        live.ledger
            .apply_fill(
                &Fill {
                    client_order_id: "seed-long".into(),
                    venue_order_id: "v-seed".into(),
                    instrument: inst.clone(),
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
        live.risk_gate_mut().set_kill_switch(true);

        let sell_6a = OrderIntent::Submit {
            client_order_id: "s-6a".into(),
            instrument: inst.clone(),
            side: Side::Sell,
            qty: Qty::new(dec!(6)),
            order_type: OrderType::Limit { price: px },
            tif: TimeInForce::Gtc,
        };
        let sell_6b = OrderIntent::Submit {
            client_order_id: "s-6b".into(),
            instrument: inst.clone(),
            side: Side::Sell,
            qty: Qty::new(dec!(6)),
            order_type: OrderType::Limit { price: px },
            tif: TimeInForce::Gtc,
        };
        let sell_4 = OrderIntent::Submit {
            client_order_id: "s-4".into(),
            instrument: inst.clone(),
            side: Side::Sell,
            qty: Qty::new(dec!(4)),
            order_type: OrderType::Limit { price: px },
            tif: TimeInForce::Gtc,
        };

        block_on_simple(live.submit_order(&sell_6a, Some(px), Currency::USD, dec!(1), &marks, 2))
            .unwrap();
        assert_eq!(live.open_order_count(), 1);

        let err = block_on_simple(live.submit_order(
            &sell_6b,
            Some(px),
            Currency::USD,
            dec!(1),
            &marks,
            3,
        ))
        .unwrap_err();
        assert!(matches!(
            err,
            EngineError::RiskRejected {
                reason: RiskRejectReason::KillSwitchArmed,
                ..
            }
        ));
        assert_eq!(router.submitted.lock().unwrap().len(), 1);

        // Selling remaining 4 brings effective position (10 - 6 - 4) to 0 and is allowed.
        block_on_simple(live.submit_order(&sell_4, Some(px), Currency::USD, dec!(1), &marks, 4))
            .unwrap();
        assert_eq!(live.open_order_count(), 2);

        // 2. Pending working buys count toward projected position weight using reference_price.
        let router_w = MockRouter {
            accept_only: true,
            ..MockRouter::default()
        };
        let mut limits_w = base_limits();
        limits_w.max_order_notional = dec!(30000);
        limits_w.max_position_weight_pct = dec!(50); // 25,000 max on 50,000 cash
        let mut live_w = LiveBackplane::new(router_w.clone(), conf, limits_w).unwrap();
        block_on_simple(live_w.reconcile_balances()).unwrap();

        let buy_150 = OrderIntent::Submit {
            client_order_id: "b-150".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(150)),
            order_type: OrderType::Limit {
                price: Price::try_new(dec!(80)).unwrap(),
            },
            tif: TimeInForce::Gtc,
        };
        let buy_150_b = OrderIntent::Submit {
            client_order_id: "b-150-b".into(),
            instrument: inst,
            side: Side::Buy,
            qty: Qty::new(dec!(150)),
            order_type: OrderType::Limit {
                price: Price::try_new(dec!(80)).unwrap(),
            },
            tif: TimeInForce::Gtc,
        };
        block_on_simple(live_w.submit_order(
            &buy_150,
            Some(px),
            Currency::USD,
            dec!(1),
            &marks,
            10,
        ))
        .unwrap();
        // Working 150 + new 150 = 300 shares @ ref_px 100 = 30,000 (60% > 50%) -> rejected!
        let err = block_on_simple(live_w.submit_order(
            &buy_150_b,
            Some(px),
            Currency::USD,
            dec!(1),
            &marks,
            11,
        ))
        .unwrap_err();
        assert!(matches!(
            err,
            EngineError::RiskRejected {
                reason: RiskRejectReason::PositionWeightExceeded { .. },
                ..
            }
        ));
        assert_eq!(router_w.submitted.lock().unwrap().len(), 1);
    }

    #[test]
    fn live_exits_may_exceed_the_order_limit_but_only_once() {
        let conf = LiveConfirmation {
            live: true,
            yes_live: true,
        };
        let inst: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let px = Price::try_new(dec!(100)).unwrap();
        let marks = BTreeMap::from([(inst.clone(), px)]);
        let limits = RiskLimits {
            max_order_notional: dec!(500),
            max_position_weight_pct: dec!(100),
            ..base_limits()
        };
        let router = MockRouter {
            accept_only: true,
            ..MockRouter::default()
        };
        let mut live = LiveBackplane::new(router, conf, limits).unwrap();
        block_on_simple(live.reconcile_balances()).unwrap();
        let seed = Fill {
            client_order_id: "seed".into(),
            venue_order_id: "seed".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            fill_price: px,
            fill_qty: Qty::new(dec!(10)),
            fee: Money::zero(Currency::USD),
            ts_ns: 1,
        };
        live.ledger
            .apply_fill(&seed, Currency::USD, dec!(1))
            .unwrap();
        let order = |id: &str, side, qty| OrderIntent::Submit {
            client_order_id: id.into(),
            instrument: inst.clone(),
            side,
            qty: Qty::new(qty),
            order_type: OrderType::Limit { price: px },
            tif: TimeInForce::Gtc,
        };
        let amend = |id: &str, qty| OrderIntent::Amend {
            client_order_id: id.into(),
            instrument: inst.clone(),
            new_qty: Some(Qty::new(qty)),
            new_limit: None,
        };
        let mut blocked = |intent: &OrderIntent| {
            let sent = block_on_simple(live.submit_order(
                intent,
                Some(px),
                Currency::USD,
                dec!(1),
                &marks,
                2,
            ));
            match sent {
                Ok(_) => false,
                Err(EngineError::RiskRejected {
                    reason: RiskRejectReason::OrderNotionalExceeded { .. },
                    ..
                }) => true,
                Err(other) => panic!("unexpected error: {other}"),
            }
        };
        assert!(blocked(&order("entry", Side::Buy, dec!(6))));
        assert!(blocked(&order("flip", Side::Sell, dec!(11))));
        // A waiting buy must not make room for a second exit.
        assert!(!blocked(&order("small", Side::Buy, dec!(5))));
        assert!(!blocked(&order("more", Side::Buy, dec!(5))));
        assert!(!blocked(&order("exit", Side::Sell, dec!(8))));
        assert!(blocked(&order("again", Side::Sell, dec!(8))));
        // The amended order's own old quantity does not count against it.
        assert!(!blocked(&amend("exit", dec!(10))));
        assert!(blocked(&amend("exit", dec!(11))));
        assert!(blocked(&amend("small", dec!(6))));
        assert!(blocked(&amend("unknown", dec!(6))));
    }

    #[test]
    fn live_counts_from_the_cost_because_its_prices_have_no_date() {
        const DAY: i64 = 86_400 * 1_000_000_000;
        let conf = LiveConfirmation {
            live: true,
            yes_live: true,
        };
        let limits = RiskLimits {
            max_order_notional: dec!(50000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(500),
            kill_switch_armed: false,
        };
        let router = MockRouter {
            accept_only: true,
            ..MockRouter::default()
        };
        let mut live = LiveBackplane::new(router, conf, limits).unwrap();
        block_on_simple(live.reconcile_balances()).unwrap();
        let aapl: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let px = |v: i64| Price::try_new(Decimal::from(v)).unwrap();
        // Bought at 1000 at some time before.
        let mut held = Position::new(aapl.clone(), Currency::USD, dec!(1));
        held.apply_fill(&Fill {
            client_order_id: "old".into(),
            venue_order_id: "old".into(),
            instrument: aapl.clone(),
            side: Side::Buy,
            fill_price: px(1000),
            fill_qty: Qty::new(dec!(10)),
            fee: Money::zero(Currency::USD),
            ts_ns: 0,
        })
        .unwrap();
        live.ledger
            .set_positions(std::slice::from_ref(&held), |_| None)
            .unwrap();

        let buy = |live: &mut LiveBackplane<MockRouter>, id: &str, day: i64, aapl_now| {
            let order = OrderIntent::Submit {
                client_order_id: id.into(),
                instrument: "ALPACA:MSFT".parse().unwrap(),
                side: Side::Buy,
                qty: Qty::new(dec!(1)),
                order_type: OrderType::Limit { price: px(1) },
                tif: TimeInForce::Gtc,
            };
            let marks = BTreeMap::from([(aapl.clone(), px(aapl_now))]);
            let sent = live.submit_order(
                &order,
                Some(px(1)),
                Currency::USD,
                dec!(1),
                &marks,
                day * DAY,
            );
            match block_on_simple(sent) {
                Ok(_) => None,
                Err(EngineError::RiskRejected {
                    reason:
                        RiskRejectReason::DailyLossExceeded {
                            daily_pnl, unsure, ..
                        },
                    ..
                }) => Some((daily_pnl, unsure.len())),
                Err(other) => panic!("{other}"),
            }
        };
        assert_eq!(buy(&mut live, "a", 4, 940), Some((dec!(-600), 1)));
        assert_eq!(buy(&mut live, "b", 4, 970), None);
        // Monday's 970 may not have been its close.
        assert_eq!(buy(&mut live, "c", 5, 960), None);
        assert_eq!(buy(&mut live, "d", 5, 920), Some((dec!(-800), 1)));
        // Sold elsewhere: the loss made until then stays, as far as it was seen.
        block_on_simple(live.reconcile_positions()).unwrap();
        assert!(live.ledger().positions.is_empty());
        assert_eq!(buy(&mut live, "e", 5, 1000), Some((dec!(-800), 0)));
        assert_eq!(buy(&mut live, "f", 6, 1000), None);
        // A price from last week is no start either: the whole loss counts, as it always did.
        live.ledger.set_positions(&[held], |_| None).unwrap();
        assert_eq!(buy(&mut live, "g", 6, 600), Some((dec!(-4000), 1)));
        assert_eq!(buy(&mut live, "h", 12, 600), Some((dec!(-4000), 1)));

        // The clock went back. What was lost on that day is gone, so nothing may add risk.
        let msft: InstrumentId = "ALPACA:MSFT".parse().unwrap();
        let order = |side| OrderIntent::Submit {
            client_order_id: format!("back-{side}"),
            instrument: if side == Side::Buy { &msft } else { &aapl }.clone(),
            side,
            qty: Qty::new(dec!(1)),
            order_type: OrderType::Limit { price: px(1) },
            tif: TimeInForce::Gtc,
        };
        let marks = BTreeMap::from([(aapl.clone(), px(1000))]);
        for (side, price, allowed) in [(Side::Buy, 1, false), (Side::Sell, 1000, true)] {
            let (order, price) = (order(side), Some(px(price)));
            let sent = live.submit_order(&order, price, Currency::USD, dec!(1), &marks, 11 * DAY);
            assert_eq!(block_on_simple(sent).is_ok(), allowed);
        }
    }

    #[test]
    fn what_the_venue_already_knows_counts() {
        let aapl: InstrumentId = "AAPL".parse().unwrap();
        let order = |side, qty| OrderIntent::Submit {
            client_order_id: "new".into(),
            instrument: aapl.clone(),
            side,
            qty: Qty::new(qty),
            order_type: OrderType::Limit {
                price: Price::try_new(dec!(100)).unwrap(),
            },
            tif: TimeInForce::Day,
        };
        let price = Price::try_new(dec!(100)).unwrap();
        let marks = BTreeMap::from([(aapl.clone(), price)]);
        let fresh = || {
            let confirmed = LiveConfirmation {
                live: true,
                yes_live: true,
            };
            let mut bp =
                LiveBackplane::new(MockRouter::default(), confirmed, base_limits()).unwrap();
            block_on_simple(bp.reconcile_balances()).unwrap();
            bp
        };
        let check = |bp: &mut LiveBackplane<MockRouter>, intent: &OrderIntent| {
            bp.check_order(intent, Some(price), Currency::USD, Decimal::ONE, &marks, 1)
        };

        let mut bp = fresh();
        check(&mut bp, &order(Side::Buy, dec!(90))).unwrap();
        assert!(
            bp.router.submitted.lock().unwrap().is_empty(),
            "only checked"
        );

        // 170 waiting shares and 90 more are over half of the 50,000 dollars.
        bp.track_open_order("old".into(), aapl.clone(), Side::Buy, dec!(170));
        assert_eq!(bp.open_order_count(), 1);
        let refused = check(&mut bp, &order(Side::Buy, dec!(90))).unwrap_err();
        assert!(refused.to_string().contains("position weight"), "{refused}");

        let mut bp = fresh();
        bp.set_venue_result(Money::new(dec!(-2000), Currency::USD));
        let refused = check(&mut bp, &order(Side::Buy, dec!(1))).unwrap_err();
        assert!(
            refused.to_string().contains("daily loss limit"),
            "{refused}"
        );
        let sent = block_on_simple(bp.submit_order(
            &order(Side::Buy, dec!(1)),
            Some(price),
            Currency::USD,
            Decimal::ONE,
            &marks,
            1,
        ));
        assert!(sent.is_err() && bp.router.submitted.lock().unwrap().is_empty());
        bp.set_venue_result(Money::new(dec!(-1999), Currency::USD));
        check(&mut bp, &order(Side::Buy, dec!(1))).unwrap();
    }
}
