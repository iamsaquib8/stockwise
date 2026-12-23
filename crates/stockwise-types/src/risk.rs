//! Pre-trade and portfolio risk limit configuration (`RiskLimits`).

use crate::error::TypesError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// Deterministic pre-trade and intraday portfolio risk limits enforced by the engine risk gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskLimits {
    /// Maximum gross notional allowed for any single submitted order (`> 0`), except one that only
    /// reduces a position.
    pub max_order_notional: Decimal,
    /// Maximum gross position notional as a percentage of account equity (`> 0`, e.g. `25` for 25%).
    pub max_position_weight_pct: Decimal,
    /// Loss since the start of the UTC day at which no more risk is added (`> 0`). It is the account
    /// value now less the value then, without deposits, in the order's currency. What a holding
    /// gained or lost on earlier days does not count.
    pub max_daily_loss: Decimal,
    /// Emergency kill-switch flag; when `true`, all new risk-increasing order submissions are blocked.
    pub kill_switch_armed: bool,
}

impl RiskLimits {
    /// Validate that all numeric risk thresholds are strictly positive.
    pub fn validate(&self) -> Result<(), TypesError> {
        if self.max_order_notional <= Decimal::ZERO {
            return Err(TypesError::InvalidRiskLimit {
                field: "max_order_notional",
                value: self.max_order_notional,
            });
        }
        if self.max_position_weight_pct <= Decimal::ZERO {
            return Err(TypesError::InvalidRiskLimit {
                field: "max_position_weight_pct",
                value: self.max_position_weight_pct,
            });
        }
        if self.max_daily_loss <= Decimal::ZERO {
            return Err(TypesError::InvalidRiskLimit {
                field: "max_daily_loss",
                value: self.max_daily_loss,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    #[test]
    fn risk_limits_validates_thresholds_and_roundtrips_json() {
        let limits = RiskLimits {
            max_order_notional: dec!(50000),
            max_position_weight_pct: dec!(25),
            max_daily_loss: dec!(2500),
            kill_switch_armed: false,
        };
        assert!(limits.validate().is_ok());

        let json = serde_json::to_string(&limits).unwrap();
        let decoded: RiskLimits = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, limits);

        let bad_notional = RiskLimits {
            max_order_notional: dec!(0),
            ..limits
        };
        assert_eq!(
            bad_notional.validate(),
            Err(TypesError::InvalidRiskLimit {
                field: "max_order_notional",
                value: dec!(0),
            })
        );

        let bad_weight = RiskLimits {
            max_position_weight_pct: dec!(-5),
            ..limits
        };
        assert_eq!(
            bad_weight.validate(),
            Err(TypesError::InvalidRiskLimit {
                field: "max_position_weight_pct",
                value: dec!(-5),
            })
        );

        let bad_loss = RiskLimits {
            max_daily_loss: dec!(0),
            ..limits
        };
        assert_eq!(
            bad_loss.validate(),
            Err(TypesError::InvalidRiskLimit {
                field: "max_daily_loss",
                value: dec!(0),
            })
        );
    }
}
