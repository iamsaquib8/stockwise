//! Safety-gated `LiveBackplane` bridging any [`LiveOrderRouter`] with mandatory
//! dual confirmation, pre-trade [`RiskGate`], ledger reconciliation, and emergency cancel-all.

use crate::error::EngineError;
use crate::ledger::PortfolioLedger;
use crate::risk_gate::RiskGate;
use async_trait::async_trait;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use stockwise_types::{
    Currency, ExecutionEvent, InstrumentId, Money, OrderIntent, Position, Price, RiskLimits,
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
    open_orders: BTreeMap<String, InstrumentId>,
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

    /// Validate `intent` through [`RiskGate`] (with mandatory `reference_price` for market orders),
    /// route to the live venue, and reconcile the resulting [`ExecutionEvent`] into [`PortfolioLedger`].
    pub async fn submit_order(
        &mut self,
        intent: &OrderIntent,
        reference_price: Option<Price>,
        currency: Currency,
        multiplier: Decimal,
        marks: &BTreeMap<InstrumentId, Price>,
        now_ns: i64,
    ) -> Result<ExecutionEvent, EngineError> {
        if !self.confirmation.is_confirmed() {
            return Err(EngineError::LiveNotConfirmed);
        }
        if let Err(reason) = self.risk_gate.check_order(
            intent,
            reference_price,
            multiplier,
            currency,
            &self.ledger,
            marks,
            now_ns,
        ) {
            return Err(EngineError::RiskRejected {
                client_order_id: intent.client_order_id().to_string(),
                reason,
            });
        }

        let exec = self.router.submit(intent).await?;
        match &exec {
            ExecutionEvent::Accepted {
                client_order_id, ..
            } => {
                self.open_orders
                    .insert(client_order_id.clone(), intent.instrument().clone());
            }
            ExecutionEvent::Filled(fill) => {
                self.open_orders.remove(&fill.client_order_id);
                self.ledger.apply_fill(fill, currency, multiplier)?;
            }
            ExecutionEvent::Cancelled { client_order_id }
            | ExecutionEvent::Rejected {
                client_order_id, ..
            } => {
                self.open_orders.remove(client_order_id);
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
        self.ledger.positions.clear();
        for pos in &positions {
            self.ledger
                .positions
                .insert(pos.instrument.clone(), pos.clone());
        }
        Ok(positions)
    }

    /// Arm the kill switch and send cancellation requests for every tracked open order.
    pub async fn emergency_cancel_all(&mut self) -> Result<Vec<ExecutionEvent>, EngineError> {
        self.risk_gate.set_kill_switch(true);
        let pending: Vec<(String, InstrumentId)> = self
            .open_orders
            .iter()
            .map(|(cid, inst)| (cid.clone(), inst.clone()))
            .collect();
        let mut results = Vec::with_capacity(pending.len());
        for (cid, inst) in pending {
            let ev = self.router.cancel(&cid, &inst).await?;
            self.open_orders.remove(&cid);
            results.push(ev);
        }
        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::RiskRejectReason;
    use rust_decimal_macros::dec;
    use std::sync::{Arc, Mutex};
    use stockwise_types::{Fill, OrderType, Qty, Side, TimeInForce};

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
}
