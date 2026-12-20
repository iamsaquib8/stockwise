//! Order intents, order types, time-in-force policies, fills, and execution events.

use crate::error::TypesError;
use crate::instrument::InstrumentId;
use crate::money::{Money, Price, Qty, Side};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// Execution price instruction for a submitted order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OrderType {
    /// Immediate market execution at best available venue prices.
    Market,
    /// Resting or marketable limit order capped at `price`.
    Limit {
        /// Limit price (`> 0`).
        price: Price,
    },
    /// Stop-market order triggered when market reaches `trigger`.
    Stop {
        /// Stop trigger price (`> 0`).
        trigger: Price,
    },
    /// Stop-limit order posting a limit at `limit` once `trigger` trades.
    StopLimit {
        /// Stop trigger price (`> 0`).
        trigger: Price,
        /// Limit execution price (`> 0`).
        limit: Price,
    },
}

/// Order lifetime policy at the execution venue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum TimeInForce {
    /// Good for the current trading session / day.
    Day,
    /// Good-til-cancelled.
    Gtc,
    /// Immediate-or-cancel (partial fill allowed, remainder cancelled).
    Ioc,
    /// Fill-or-kill (entire quantity immediately or cancel completely).
    Fok,
}

/// Outbound order lifecycle request emitted by strategies / engine toward a venue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrderIntent {
    /// Submit a new order.
    Submit {
        /// Strategy/engine-assigned idempotent client order identifier.
        client_order_id: String,
        /// Target instrument.
        instrument: InstrumentId,
        /// Buy or Sell direction.
        side: Side,
        /// Unsigned order quantity (`> 0`).
        qty: Qty,
        /// Market, Limit, Stop, or StopLimit parameters.
        order_type: OrderType,
        /// Time-in-force instruction.
        tif: TimeInForce,
    },
    /// Cancel an active order by `client_order_id`.
    Cancel {
        /// Client order identifier to cancel.
        client_order_id: String,
        /// Target instrument.
        instrument: InstrumentId,
    },
    /// Amend quantity and/or limit price of an active order.
    Amend {
        /// Client order identifier to amend.
        client_order_id: String,
        /// Target instrument.
        instrument: InstrumentId,
        /// Replacement order quantity (`> 0`), if changing quantity.
        new_qty: Option<Qty>,
        /// Replacement limit price (`> 0`), if changing price.
        new_limit: Option<Price>,
    },
}

impl OrderIntent {
    /// Return the `client_order_id` referenced by this intent.
    pub fn client_order_id(&self) -> &str {
        match self {
            Self::Submit {
                client_order_id, ..
            }
            | Self::Cancel {
                client_order_id, ..
            }
            | Self::Amend {
                client_order_id, ..
            } => client_order_id,
        }
    }

    /// Return the `InstrumentId` targeted by this intent.
    pub fn instrument(&self) -> &InstrumentId {
        match self {
            Self::Submit { instrument, .. }
            | Self::Cancel { instrument, .. }
            | Self::Amend { instrument, .. } => instrument,
        }
    }

    /// Validate structural invariants (non-empty `client_order_id`, strictly positive quantities,
    /// and non-empty `Amend`).
    pub fn validate(&self) -> Result<(), TypesError> {
        if self.client_order_id().trim().is_empty() {
            return Err(TypesError::EmptyOrderId);
        }
        match self {
            Self::Submit {
                qty, order_type, ..
            } => {
                if qty.as_decimal() <= Decimal::ZERO {
                    return Err(TypesError::InvalidOrderQty(qty.as_decimal()));
                }
                match order_type {
                    OrderType::Market => {}
                    OrderType::Limit { price } => {
                        if price.as_decimal() <= Decimal::ZERO {
                            return Err(TypesError::NonPositivePrice(price.as_decimal()));
                        }
                    }
                    OrderType::Stop { trigger } => {
                        if trigger.as_decimal() <= Decimal::ZERO {
                            return Err(TypesError::NonPositivePrice(trigger.as_decimal()));
                        }
                    }
                    OrderType::StopLimit { trigger, limit } => {
                        if trigger.as_decimal() <= Decimal::ZERO {
                            return Err(TypesError::NonPositivePrice(trigger.as_decimal()));
                        }
                        if limit.as_decimal() <= Decimal::ZERO {
                            return Err(TypesError::NonPositivePrice(limit.as_decimal()));
                        }
                    }
                }
            }
            Self::Cancel { .. } => {}
            Self::Amend {
                new_qty, new_limit, ..
            } => {
                if new_qty.is_none() && new_limit.is_none() {
                    return Err(TypesError::EmptyOrderAmend);
                }
                if let Some(qty) = new_qty
                    && qty.as_decimal() <= Decimal::ZERO
                {
                    return Err(TypesError::InvalidOrderQty(qty.as_decimal()));
                }
                if let Some(limit) = new_limit
                    && limit.as_decimal() <= Decimal::ZERO
                {
                    return Err(TypesError::NonPositivePrice(limit.as_decimal()));
                }
            }
        }
        Ok(())
    }
}

/// Trade execution fill report from a venue or backtest matching engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fill {
    /// Client order identifier that originated the order.
    pub client_order_id: String,
    /// Exchange / broker order identifier.
    pub venue_order_id: String,
    /// Executed instrument.
    pub instrument: InstrumentId,
    /// Execution direction (`Side::Buy` or `Side::Sell`).
    pub side: Side,
    /// Executed unit price (`> 0`).
    pub fill_price: Price,
    /// Executed unsigned magnitude (`> 0`).
    pub fill_qty: Qty,
    /// Commission / exchange fee (negative for maker rebates).
    pub fee: Money,
    /// Execution timestamp in UTC nanoseconds.
    pub ts_ns: i64,
}

impl Fill {
    /// Compute gross traded notional (`fill_qty * fill_price * multiplier`), validating
    /// `fill_qty > 0` and `multiplier > 0`.
    pub fn notional(&self, multiplier: Decimal) -> Result<Decimal, TypesError> {
        if self.fill_qty.as_decimal() <= Decimal::ZERO {
            return Err(TypesError::InvalidFillQty(self.fill_qty.as_decimal()));
        }
        if self.fill_price.as_decimal() <= Decimal::ZERO {
            return Err(TypesError::NonPositivePrice(self.fill_price.as_decimal()));
        }
        if multiplier <= Decimal::ZERO {
            return Err(TypesError::InvalidMultiplier(multiplier));
        }
        self.fill_qty
            .as_decimal()
            .checked_mul(self.fill_price.as_decimal())
            .and_then(|v| v.checked_mul(multiplier))
            .ok_or(TypesError::ArithmeticOverflow)
    }
}

/// Inbound order state transition or fill reported by an execution venue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExecutionEvent {
    /// Venue acknowledged and accepted the order.
    Accepted {
        /// Client order identifier.
        client_order_id: String,
        /// Venue-assigned order identifier.
        venue_order_id: String,
    },
    /// Partial or complete trade execution fill.
    Filled(Fill),
    /// Order cancelled at venue.
    Cancelled {
        /// Client order identifier.
        client_order_id: String,
    },
    /// Order or request rejected by risk gate or venue.
    Rejected {
        /// Client order identifier.
        client_order_id: String,
        /// Human-readable rejection reason.
        reason: String,
    },
}

impl ExecutionEvent {
    /// Return the `client_order_id` associated with this execution event.
    pub fn client_order_id(&self) -> &str {
        match self {
            Self::Accepted {
                client_order_id, ..
            }
            | Self::Cancelled { client_order_id }
            | Self::Rejected {
                client_order_id, ..
            } => client_order_id,
            Self::Filled(fill) => &fill.client_order_id,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::money::Currency;
    use rust_decimal_macros::dec;

    #[test]
    fn order_intent_validates_and_roundtrips_json() {
        let id: InstrumentId = "BINANCE:BTCUSDT".parse().unwrap();
        let submit = OrderIntent::Submit {
            client_order_id: "ord-1".into(),
            instrument: id.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(0.25)),
            order_type: OrderType::StopLimit {
                trigger: Price::try_new(dec!(65000)).unwrap(),
                limit: Price::try_new(dec!(65100)).unwrap(),
            },
            tif: TimeInForce::Gtc,
        };
        assert!(submit.validate().is_ok());
        assert_eq!(submit.client_order_id(), "ord-1");
        assert_eq!(submit.instrument(), &id);

        let json = serde_json::to_string(&submit).unwrap();
        let decoded: OrderIntent = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, submit);

        let bad_qty = OrderIntent::Submit {
            client_order_id: "ord-2".into(),
            instrument: id.clone(),
            side: Side::Sell,
            qty: Qty::new(dec!(0)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };
        assert_eq!(
            bad_qty.validate(),
            Err(TypesError::InvalidOrderQty(dec!(0)))
        );

        let empty_id = OrderIntent::Cancel {
            client_order_id: "   ".into(),
            instrument: id.clone(),
        };
        assert_eq!(empty_id.validate(), Err(TypesError::EmptyOrderId));

        let empty_amend = OrderIntent::Amend {
            client_order_id: "ord-1".into(),
            instrument: id,
            new_qty: None,
            new_limit: None,
        };
        assert_eq!(empty_amend.validate(), Err(TypesError::EmptyOrderAmend));
    }

    #[test]
    fn fill_notional_and_execution_event_roundtrip_json() {
        let id: InstrumentId = "CME:ESZ6".parse().unwrap();
        let fill = Fill {
            client_order_id: "c-10".into(),
            venue_order_id: "v-99".into(),
            instrument: id,
            side: Side::Buy,
            fill_price: Price::try_new(dec!(5100.25)).unwrap(),
            fill_qty: Qty::new(dec!(2)),
            fee: Money::new(dec!(4.50), Currency::USD),
            ts_ns: 123_456,
        };
        // 2 contracts * 5100.25 * $50 multiplier = $510,025.00
        assert_eq!(fill.notional(dec!(50)).unwrap(), dec!(510025.00));
        assert_eq!(
            fill.notional(dec!(0)),
            Err(TypesError::InvalidMultiplier(dec!(0)))
        );

        let event = ExecutionEvent::Filled(fill);
        assert_eq!(event.client_order_id(), "c-10");
        let json = serde_json::to_string(&event).unwrap();
        let decoded: ExecutionEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, event);
    }
}
