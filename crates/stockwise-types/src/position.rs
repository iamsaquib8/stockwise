//! Signed multi-lot FIFO position accounting with minor-unit fee conservation.

use crate::error::TypesError;
use crate::instrument::InstrumentId;
use crate::money::{Currency, Money, Price, Qty, Side};
use crate::order::Fill;
use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};

/// Open FIFO tax/accounting lot carrying signed quantity (`> 0` long, `< 0` short),
/// execution entry price, unamortized open fee, and opening timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lot {
    /// Signed open lot quantity (`> 0` long, `< 0` short).
    pub qty: Qty,
    /// Per-unit entry price (`> 0`).
    pub unit_cost: Price,
    /// Remaining unamortized opening fee denominated in the parent `Position::currency`.
    pub fee: Decimal,
    /// Opening fill timestamp in UTC nanoseconds.
    pub opened_ts_ns: i64,
}

/// Multi-lot FIFO position tracker supporting symmetric long/short netting,
/// flip-through-zero fills, contract multipliers, and exact minor-unit fee apportionment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Position {
    /// Canonical instrument held by this position.
    pub instrument: InstrumentId,
    /// Settlement / quote currency for P&L and fees.
    pub currency: Currency,
    /// Contract notional multiplier (`> 0`; `1` for spot equities/crypto).
    pub multiplier: Decimal,
    /// Open FIFO lots (all sharing the current net position sign when non-empty).
    pub lots: Vec<Lot>,
    /// Cumulative net realized P&L (after realized open and close fees) in `currency`.
    pub realized_pnl: Decimal,
}

impl Position {
    /// Create a flat `Position` with zero lots and zero realized P&L.
    pub fn new(instrument: InstrumentId, currency: Currency, multiplier: Decimal) -> Self {
        Self {
            instrument,
            currency,
            multiplier,
            lots: Vec::new(),
            realized_pnl: Decimal::ZERO,
        }
    }

    /// Apply an execution `Fill` using FIFO matching against opposing-sign lots,
    /// splitting fees across partial lot closes and flip-through-zero fills via
    /// `Money::apportion_minor`. Returns the incremental realized P&L produced by `fill`.
    pub fn apply_fill(&mut self, fill: &Fill) -> Result<Decimal, TypesError> {
        if fill.instrument != self.instrument {
            return Err(TypesError::InstrumentMismatch {
                expected: self.instrument.clone(),
                actual: fill.instrument.clone(),
            });
        }
        if fill.fee.currency != self.currency {
            return Err(TypesError::CurrencyMismatch {
                expected: self.currency,
                actual: fill.fee.currency,
            });
        }
        if self.multiplier <= Decimal::ZERO {
            return Err(TypesError::InvalidMultiplier(self.multiplier));
        }
        if fill.fill_price.as_decimal() <= Decimal::ZERO {
            return Err(TypesError::NonPositivePrice(fill.fill_price.as_decimal()));
        }
        if fill.fill_qty.as_decimal() <= Decimal::ZERO {
            return Err(TypesError::InvalidFillQty(fill.fill_qty.as_decimal()));
        }

        let fill_abs = fill.fill_qty.as_decimal();
        let fill_sign = fill.side.sign();
        let fill_px = fill.fill_price.as_decimal();

        let mut opposing_abs = Decimal::ZERO;
        for lot in &self.lots {
            if lot_opposes_fill(lot, fill.side) {
                opposing_abs = opposing_abs
                    .checked_add(lot.qty.as_decimal().abs())
                    .ok_or(TypesError::ArithmeticOverflow)?;
            }
        }

        if opposing_abs.is_zero() {
            self.lots.retain(|l| !l.qty.as_decimal().is_zero());
            let signed_qty = fill_abs
                .checked_mul(fill_sign)
                .ok_or(TypesError::ArithmeticOverflow)?;
            self.lots.push(Lot {
                qty: Qty::new(signed_qty),
                unit_cost: fill.fill_price,
                fee: fill.fee.amount,
                opened_ts_ns: fill.ts_ns,
            });
            return Ok(Decimal::ZERO);
        }

        let total_closed_abs = fill_abs.min(opposing_abs);
        let opened_residual_abs = fill_abs
            .checked_sub(total_closed_abs)
            .ok_or(TypesError::ArithmeticOverflow)?;

        let (close_fill_fee, open_fill_fee) = if opened_residual_abs.is_zero() {
            (fill.fee.amount, Decimal::ZERO)
        } else {
            split_fee_minor(
                fill.fee.amount,
                self.currency,
                total_closed_abs,
                opened_residual_abs,
            )?
        };

        let mut next_lots = Vec::with_capacity(self.lots.len() + 1);
        let mut remaining_to_close = total_closed_abs;
        let mut realized_delta = Decimal::ZERO;

        for lot in &self.lots {
            if lot_opposes_fill(lot, fill.side) && remaining_to_close > Decimal::ZERO {
                let lot_q = lot.qty.as_decimal();
                let lot_sign = if lot_q > Decimal::ZERO {
                    Decimal::ONE
                } else {
                    Decimal::NEGATIVE_ONE
                };
                let lot_abs = lot_q.abs();
                let price_diff = fill_px
                    .checked_sub(lot.unit_cost.as_decimal())
                    .ok_or(TypesError::ArithmeticOverflow)?;

                if remaining_to_close >= lot_abs {
                    let gross = lot_q
                        .checked_mul(price_diff)
                        .and_then(|v| v.checked_mul(self.multiplier))
                        .ok_or(TypesError::ArithmeticOverflow)?;
                    let net_lot_pnl = gross
                        .checked_sub(lot.fee)
                        .ok_or(TypesError::ArithmeticOverflow)?;
                    realized_delta = realized_delta
                        .checked_add(net_lot_pnl)
                        .ok_or(TypesError::ArithmeticOverflow)?;
                    remaining_to_close = remaining_to_close
                        .checked_sub(lot_abs)
                        .ok_or(TypesError::ArithmeticOverflow)?;
                } else {
                    let closed_abs = remaining_to_close;
                    let left_abs = lot_abs
                        .checked_sub(closed_abs)
                        .ok_or(TypesError::ArithmeticOverflow)?;
                    let (closed_open_fee, left_open_fee) =
                        split_fee_minor(lot.fee, self.currency, closed_abs, left_abs)?;
                    let closed_signed = closed_abs
                        .checked_mul(lot_sign)
                        .ok_or(TypesError::ArithmeticOverflow)?;
                    let gross = closed_signed
                        .checked_mul(price_diff)
                        .and_then(|v| v.checked_mul(self.multiplier))
                        .ok_or(TypesError::ArithmeticOverflow)?;
                    let net_lot_pnl = gross
                        .checked_sub(closed_open_fee)
                        .ok_or(TypesError::ArithmeticOverflow)?;
                    realized_delta = realized_delta
                        .checked_add(net_lot_pnl)
                        .ok_or(TypesError::ArithmeticOverflow)?;
                    remaining_to_close = Decimal::ZERO;

                    let left_signed = left_abs
                        .checked_mul(lot_sign)
                        .ok_or(TypesError::ArithmeticOverflow)?;
                    next_lots.push(Lot {
                        qty: Qty::new(left_signed),
                        unit_cost: lot.unit_cost,
                        fee: left_open_fee,
                        opened_ts_ns: lot.opened_ts_ns,
                    });
                }
            } else if !lot.qty.is_zero() {
                next_lots.push(*lot);
            }
        }

        realized_delta = realized_delta
            .checked_sub(close_fill_fee)
            .ok_or(TypesError::ArithmeticOverflow)?;
        let next_realized_pnl = self
            .realized_pnl
            .checked_add(realized_delta)
            .ok_or(TypesError::ArithmeticOverflow)?;

        if opened_residual_abs > Decimal::ZERO {
            let residual_signed = opened_residual_abs
                .checked_mul(fill_sign)
                .ok_or(TypesError::ArithmeticOverflow)?;
            next_lots.push(Lot {
                qty: Qty::new(residual_signed),
                unit_cost: fill.fill_price,
                fee: open_fill_fee,
                opened_ts_ns: fill.ts_ns,
            });
        }

        self.lots = next_lots;
        self.realized_pnl = next_realized_pnl;
        Ok(realized_delta)
    }

    /// Fallible net signed open quantity across all open FIFO lots (`0` when flat).
    pub fn checked_net_qty(&self) -> Result<Decimal, TypesError> {
        self.lots.iter().try_fold(Decimal::ZERO, |acc, lot| {
            acc.checked_add(lot.qty.as_decimal())
                .ok_or(TypesError::ArithmeticOverflow)
        })
    }

    /// Net signed open quantity across all open FIFO lots (`0` when flat).
    pub fn net_qty(&self) -> Decimal {
        self.lots
            .iter()
            .fold(Decimal::ZERO, |acc, lot| acc + lot.qty.as_decimal())
    }

    /// Fallible quantity-weighted average entry `unit_cost` across open lots, or `Ok(None)` when flat.
    pub fn checked_avg_unit_cost(&self) -> Result<Option<Decimal>, TypesError> {
        if self.lots.is_empty() || self.checked_net_qty()?.is_zero() {
            return Ok(None);
        }
        let mut total_abs_qty = Decimal::ZERO;
        let mut weighted_cost = Decimal::ZERO;
        for lot in &self.lots {
            let abs_q = lot.qty.as_decimal().abs();
            total_abs_qty = total_abs_qty
                .checked_add(abs_q)
                .ok_or(TypesError::ArithmeticOverflow)?;
            let term = abs_q
                .checked_mul(lot.unit_cost.as_decimal())
                .ok_or(TypesError::ArithmeticOverflow)?;
            weighted_cost = weighted_cost
                .checked_add(term)
                .ok_or(TypesError::ArithmeticOverflow)?;
        }
        if total_abs_qty.is_zero() {
            Ok(None)
        } else {
            weighted_cost
                .checked_div(total_abs_qty)
                .map(Some)
                .ok_or(TypesError::ArithmeticOverflow)
        }
    }

    /// Quantity-weighted average entry `unit_cost` across open lots, or `None` when flat.
    pub fn avg_unit_cost(&self) -> Option<Decimal> {
        if self.lots.is_empty() || self.net_qty().is_zero() {
            return None;
        }
        let mut total_abs_qty = Decimal::ZERO;
        let mut weighted_cost = Decimal::ZERO;
        for lot in &self.lots {
            let abs_q = lot.qty.as_decimal().abs();
            total_abs_qty = total_abs_qty.checked_add(abs_q)?;
            let cost = abs_q.checked_mul(lot.unit_cost.as_decimal())?;
            weighted_cost = weighted_cost.checked_add(cost)?;
        }
        weighted_cost.checked_div(total_abs_qty)
    }

    /// Fallible signed mark-to-market notional value (`net_qty * mark * multiplier`).
    pub fn checked_market_value(&self, mark: Price) -> Result<Decimal, TypesError> {
        self.checked_net_qty()?
            .checked_mul(mark.as_decimal())
            .and_then(|v| v.checked_mul(self.multiplier))
            .ok_or(TypesError::ArithmeticOverflow)
    }

    /// Signed mark-to-market notional value (`net_qty * mark * multiplier`).
    pub fn market_value(&self, mark: Price) -> Decimal {
        self.net_qty() * mark.as_decimal() * self.multiplier
    }

    /// Fallible net unrealized P&L at `mark` across all open lots, deducting unamortized `lot.fee`.
    pub fn checked_unrealized_pnl(&self, mark: Price) -> Result<Decimal, TypesError> {
        let mark_px = mark.as_decimal();
        self.lots.iter().try_fold(Decimal::ZERO, |acc, lot| {
            let diff = mark_px
                .checked_sub(lot.unit_cost.as_decimal())
                .ok_or(TypesError::ArithmeticOverflow)?;
            let gross = lot
                .qty
                .as_decimal()
                .checked_mul(diff)
                .and_then(|v| v.checked_mul(self.multiplier))
                .ok_or(TypesError::ArithmeticOverflow)?;
            let net = gross
                .checked_sub(lot.fee)
                .ok_or(TypesError::ArithmeticOverflow)?;
            acc.checked_add(net).ok_or(TypesError::ArithmeticOverflow)
        })
    }

    /// Net unrealized P&L at `mark` across all open lots, deducting unamortized open `lot.fee`.
    pub fn unrealized_pnl(&self, mark: Price) -> Decimal {
        let mark_px = mark.as_decimal();
        self.lots.iter().fold(Decimal::ZERO, |acc, lot| {
            let gross =
                lot.qty.as_decimal() * (mark_px - lot.unit_cost.as_decimal()) * self.multiplier;
            acc + (gross - lot.fee)
        })
    }
}

fn lot_opposes_fill(lot: &Lot, fill_side: Side) -> bool {
    let q = lot.qty.as_decimal();
    (fill_side == Side::Sell && q > Decimal::ZERO) || (fill_side == Side::Buy && q < Decimal::ZERO)
}

fn split_fee_minor(
    fee: Decimal,
    currency: Currency,
    a_qty: Decimal,
    b_qty: Decimal,
) -> Result<(Decimal, Decimal), TypesError> {
    if fee.is_zero() {
        return Ok((Decimal::ZERO, Decimal::ZERO));
    }
    let currency_scale = currency.minor_scale();
    let fee_scale = fee.normalize().scale();
    let mut scale = currency_scale.max(fee_scale).min(28);
    let rounded = loop {
        let mut r = if scale < fee_scale {
            fee.round_dp_with_strategy(scale, RoundingStrategy::ToZero)
        } else {
            fee
        };
        r.rescale(scale);
        if r.scale() == scale
            && r.mantissa() >= i128::from(i64::MIN)
            && r.mantissa() <= i128::from(i64::MAX)
        {
            break r;
        }
        if scale == 0 {
            return Err(TypesError::ArithmeticOverflow);
        }
        scale -= 1;
    };
    let total_minor = rounded.mantissa() as i64;
    let weights = decimal_pair_weights(a_qty, b_qty)?;
    let parts = Money::apportion_minor(total_minor, &weights)?;
    let part_a = Decimal::new(parts[0], scale);
    let reconstructed = Decimal::new(total_minor, scale);
    let part_b = if reconstructed == fee {
        Decimal::new(parts[1], scale)
    } else {
        fee.checked_sub(part_a)
            .ok_or(TypesError::ArithmeticOverflow)?
    };
    Ok((part_a, part_b))
}

fn decimal_pair_weights(a: Decimal, b: Decimal) -> Result<[u64; 2], TypesError> {
    if a <= Decimal::ZERO || b <= Decimal::ZERO {
        return Err(TypesError::InvalidAllocationWeights);
    }
    let a_norm = a.normalize();
    let b_norm = b.normalize();
    let sa = a_norm.scale();
    let sb = b_norm.scale();
    let max_s = sa.max(sb);
    let ma = a_norm.mantissa().unsigned_abs();
    let mb = b_norm.mantissa().unsigned_abs();

    let (wa_128, wb_128) = if let (Some(pa), Some(pb)) = (
        10_u128.checked_pow(max_s - sa),
        10_u128.checked_pow(max_s - sb),
    ) && let (Some(wa), Some(wb)) =
        (ma.checked_mul(pa), mb.checked_mul(pb))
    {
        (wa, wb)
    } else {
        // Extreme scale disparity (> ~10^20): shrink excess decimal places on the finer side
        let mut wa = ma;
        let mut wb = mb;
        let mut cur_sa = sa;
        let mut cur_sb = sb;
        while cur_sa > cur_sb {
            wa = (wa / 10).max(1);
            cur_sa -= 1;
        }
        while cur_sb > cur_sa {
            wb = (wb / 10).max(1);
            cur_sb -= 1;
        }
        (wa, wb)
    };

    let max_val = wa_128.max(wb_128);
    if max_val <= u128::from(u64::MAX) {
        Ok([wa_128 as u64, wb_128 as u64])
    } else {
        let shift = 128 - max_val.leading_zeros() - 64;
        let wa = ((wa_128 >> shift) as u64).max(1);
        let wb = ((wb_128 >> shift) as u64).max(1);
        Ok([wa, wb])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::money::{Money, Side};
    use rust_decimal_macros::dec;

    #[test]
    fn position_nets_long_to_short_flip_through_zero_without_drift() {
        let id: InstrumentId = "ALPACA:NVDA".parse().unwrap();
        let mut pos = Position::new(id.clone(), Currency::USD, dec!(1));

        // Buy +10 @ $100 with $1.00 fee
        pos.apply_fill(&Fill {
            client_order_id: "o1".into(),
            venue_order_id: "v1".into(),
            instrument: id.clone(),
            side: Side::Buy,
            fill_price: Price::try_new(dec!(100)).unwrap(),
            fill_qty: Qty::new(dec!(10)),
            fee: Money::new(dec!(1.00), Currency::USD),
            ts_ns: 1,
        })
        .unwrap();
        assert_eq!(pos.net_qty(), dec!(10));

        // Sell 25 @ $110 with $2.50 fee -> closes +10 (gross +$100 - $1.00 open fee - $1.00 pro-rata close fee = +$98.00), opens -15 short @ $110 with $1.50 remaining fee
        let realized = pos
            .apply_fill(&Fill {
                client_order_id: "o2".into(),
                venue_order_id: "v2".into(),
                instrument: id,
                side: Side::Sell,
                fill_price: Price::try_new(dec!(110)).unwrap(),
                fill_qty: Qty::new(dec!(25)),
                fee: Money::new(dec!(2.50), Currency::USD),
                ts_ns: 2,
            })
            .unwrap();

        assert_eq!(realized, dec!(98.00));
        assert_eq!(pos.net_qty(), dec!(-15));
        assert_eq!(pos.avg_unit_cost(), Some(dec!(110)));
        // Mark drops to $105 -> short +15 * ($110 - $105) - $1.50 open short fee = +$73.50 unrealized
        assert_eq!(
            pos.unrealized_pnl(Price::try_new(dec!(105)).unwrap()),
            dec!(73.50)
        );
    }

    #[test]
    fn position_nets_short_to_long_flip_through_zero_symmetrically() {
        let id: InstrumentId = "ALPACA:TSLA".parse().unwrap();
        let mut pos = Position::new(id.clone(), Currency::USD, dec!(1));

        // Open short -10 @ $200 with $1.00 fee
        let r0 = pos
            .apply_fill(&Fill {
                client_order_id: "s1".into(),
                venue_order_id: "vs1".into(),
                instrument: id.clone(),
                side: Side::Sell,
                fill_price: Price::try_new(dec!(200)).unwrap(),
                fill_qty: Qty::new(dec!(10)),
                fee: Money::new(dec!(1.00), Currency::USD),
                ts_ns: 10,
            })
            .unwrap();
        assert_eq!(r0, dec!(0));
        assert_eq!(pos.net_qty(), dec!(-10));
        assert_eq!(pos.avg_unit_cost(), Some(dec!(200)));
        assert_eq!(
            pos.market_value(Price::try_new(dec!(190)).unwrap()),
            dec!(-1900)
        );

        // Buy +25 @ $180 with $2.50 fee -> covers -10 short (gross +$200 - $1.00 open fee - $1.00 close fee = +$198.00),
        // opens +15 long @ $180 with $1.50 remaining open fee
        let r1 = pos
            .apply_fill(&Fill {
                client_order_id: "b1".into(),
                venue_order_id: "vb1".into(),
                instrument: id,
                side: Side::Buy,
                fill_price: Price::try_new(dec!(180)).unwrap(),
                fill_qty: Qty::new(dec!(25)),
                fee: Money::new(dec!(2.50), Currency::USD),
                ts_ns: 20,
            })
            .unwrap();

        assert_eq!(r1, dec!(198.00));
        assert_eq!(pos.realized_pnl, dec!(198.00));
        assert_eq!(pos.net_qty(), dec!(15));
        assert_eq!(pos.avg_unit_cost(), Some(dec!(180)));
        // Mark rises to $190 -> long +15 * ($190 - $180) - $1.50 open fee = +$148.50
        assert_eq!(
            pos.unrealized_pnl(Price::try_new(dec!(190)).unwrap()),
            dec!(148.50)
        );
    }

    #[test]
    fn position_conserves_every_minor_unit_across_indivisible_fees_and_futures_multiplier() {
        // Futures contract with multiplier = 50 (e.g. E-mini S&P 500) and prime-cent fees ($0.07, $0.11, $0.13)
        let id: InstrumentId = "CME:ESZ6".parse().unwrap();
        let mult = dec!(50);
        let mut pos = Position::new(id.clone(), Currency::USD, mult);
        let mut cash = dec!(0);
        let mut total_fees_paid = dec!(0);

        let fills = [
            // Open +3 contracts @ 5000.00, prime fee $0.07
            (Side::Buy, dec!(5000.00), dec!(3), dec!(0.07), 1_i64),
            // Add +2 contracts @ 5010.00, prime fee $0.05
            (Side::Buy, dec!(5010.00), dec!(2), dec!(0.05), 2_i64),
            // Partial close -1 contract @ 5020.00 (splits 3-contract lot's $0.07 fee 1:2 -> $0.02 and $0.05), fee $0.03
            (Side::Sell, dec!(5020.00), dec!(1), dec!(0.03), 3_i64),
            // Flip short: sell -7 contracts @ 4995.00 (closes +2 remaining of lot 0 + all +2 of lot 1 = 4 closed, opens -3 short), prime fee $0.11 split 4:3
            (Side::Sell, dec!(4995.00), dec!(7), dec!(0.11), 4_i64),
            // Partial cover +1 contract @ 4980.00, prime fee $0.03
            (Side::Buy, dec!(4980.00), dec!(1), dec!(0.03), 5_i64),
            // Flip back long: buy +5 contracts @ 4990.00 (closes -2 short, opens +3 long), prime fee $0.13 split 2:3
            (Side::Buy, dec!(4990.00), dec!(5), dec!(0.13), 6_i64),
        ];

        let mark = Price::try_new(dec!(5005.25)).unwrap();
        for (side, px, qty, fee, ts_ns) in fills {
            let fill = Fill {
                client_order_id: format!("c-{ts_ns}"),
                venue_order_id: format!("v-{ts_ns}"),
                instrument: id.clone(),
                side,
                fill_price: Price::try_new(px).unwrap(),
                fill_qty: Qty::new(qty),
                fee: Money::new(fee, Currency::USD),
                ts_ns,
            };
            // Cash flow: Buy spends qty * px * mult + fee; Sell receives qty * px * mult - fee
            cash -= side.sign() * qty * px * mult + fee;
            total_fees_paid += fee;

            pos.apply_fill(&fill).unwrap();

            // Exact accounting identity at every intermediate step:
            // cash + market_value(mark) == realized_pnl + unrealized_pnl(mark)
            assert_eq!(
                cash + pos.market_value(mark),
                pos.realized_pnl + pos.unrealized_pnl(mark),
                "penny drift detected after fill ts_ns={ts_ns}"
            );
            // Every remaining lot fee must have scale <= USD minor_scale (2) with zero sub-penny fractions
            for lot in &pos.lots {
                assert_eq!(lot.fee.round_dp(2), lot.fee);
            }
        }

        // Flatten final +3 long contracts @ 5005.25 with $0.07 fee
        let final_px = dec!(5005.25);
        let final_fee = dec!(0.07);
        cash -= Side::Sell.sign() * dec!(3) * final_px * mult + final_fee;
        total_fees_paid += final_fee;
        pos.apply_fill(&Fill {
            client_order_id: "c-final".into(),
            venue_order_id: "v-final".into(),
            instrument: id,
            side: Side::Sell,
            fill_price: Price::try_new(final_px).unwrap(),
            fill_qty: Qty::new(dec!(3)),
            fee: Money::new(final_fee, Currency::USD),
            ts_ns: 7,
        })
        .unwrap();

        assert!(pos.lots.is_empty());
        assert_eq!(pos.net_qty(), dec!(0));
        assert_eq!(pos.avg_unit_cost(), None);
        assert_eq!(pos.market_value(mark), dec!(0));
        assert_eq!(pos.unrealized_pnl(mark), dec!(0));
        assert_eq!(pos.realized_pnl, cash);
        assert_eq!(total_fees_paid, dec!(0.49));
    }

    #[test]
    fn position_rejects_mismatched_instrument_currency_nonpositive_qty_and_multiplier() {
        let nvda: InstrumentId = "ALPACA:NVDA".parse().unwrap();
        let aapl: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let mut pos = Position::new(nvda.clone(), Currency::USD, dec!(1));

        // Instrument mismatch
        let wrong_inst = Fill {
            client_order_id: "o1".into(),
            venue_order_id: "v1".into(),
            instrument: aapl.clone(),
            side: Side::Buy,
            fill_price: Price::try_new(dec!(100)).unwrap(),
            fill_qty: Qty::new(dec!(1)),
            fee: Money::zero(Currency::USD),
            ts_ns: 1,
        };
        assert_eq!(
            pos.apply_fill(&wrong_inst),
            Err(TypesError::InstrumentMismatch {
                expected: nvda.clone(),
                actual: aapl,
            })
        );

        // Currency mismatch
        let wrong_ccy = Fill {
            instrument: nvda.clone(),
            fee: Money::new(dec!(10), Currency::INR),
            ..wrong_inst.clone()
        };
        assert_eq!(
            pos.apply_fill(&wrong_ccy),
            Err(TypesError::CurrencyMismatch {
                expected: Currency::USD,
                actual: Currency::INR,
            })
        );

        // Zero and negative fill_qty
        for bad_q in [dec!(0), dec!(-5)] {
            let bad_fill = Fill {
                instrument: nvda.clone(),
                fill_qty: Qty::new(bad_q),
                fee: Money::zero(Currency::USD),
                ..wrong_inst.clone()
            };
            assert_eq!(
                pos.apply_fill(&bad_fill),
                Err(TypesError::InvalidFillQty(bad_q))
            );
        }

        // Invalid position multiplier
        let mut bad_mult_pos = Position::new(nvda.clone(), Currency::USD, dec!(0));
        let ok_fill = Fill {
            instrument: nvda,
            fee: Money::zero(Currency::USD),
            ..wrong_inst
        };
        assert_eq!(
            bad_mult_pos.apply_fill(&ok_fill),
            Err(TypesError::InvalidMultiplier(dec!(0)))
        );
    }

    #[test]
    fn position_handles_fractional_crypto_quantities_and_maker_rebates_at_scale_8() {
        let id: InstrumentId = "BINANCE:BTCUSDT".parse().unwrap();
        let mut pos = Position::new(id.clone(), Currency::USDT, dec!(1));

        // Buy +0.125 BTC @ 60000 USDT with -0.00000003 USDT maker rebate (negative fee)
        pos.apply_fill(&Fill {
            client_order_id: "m1".into(),
            venue_order_id: "vm1".into(),
            instrument: id.clone(),
            side: Side::Buy,
            fill_price: Price::try_new(dec!(60000)).unwrap(),
            fill_qty: Qty::new(dec!(0.125)),
            fee: Money::new(dec!(-0.00000003), Currency::USDT),
            ts_ns: 100,
        })
        .unwrap();

        // Flip short: sell 0.375 BTC @ 60100 USDT with +0.00000007 USDT taker fee
        // Closes 0.125 BTC, opens -0.250 BTC (1:2 ratio -> 7e-8 splits into 2e-8 close + 5e-8 open)
        let realized = pos
            .apply_fill(&Fill {
                client_order_id: "t1".into(),
                venue_order_id: "vt1".into(),
                instrument: id,
                side: Side::Sell,
                fill_price: Price::try_new(dec!(60100)).unwrap(),
                fill_qty: Qty::new(dec!(0.375)),
                fee: Money::new(dec!(0.00000007), Currency::USDT),
                ts_ns: 200,
            })
            .unwrap();

        // Gross on 0.125 * 100 = +12.50000000; minus (-3e-8 open fee) = +3e-8; minus (+2e-8 close fee) = +12.50000001
        assert_eq!(realized, dec!(12.50000001));
        assert_eq!(pos.net_qty(), dec!(-0.250));
        assert_eq!(pos.lots.len(), 1);
        assert_eq!(pos.lots[0].fee, dec!(0.00000005));
    }

    #[test]
    fn split_fee_minor_preserves_sign_for_sub_minor_usd_fees_and_rebates() {
        // Positive sub-minor regulatory fee: $0.016 split 99:1 must not round to $0.02 and flip residual negative.
        let (a, b) = split_fee_minor(dec!(0.016), Currency::USD, dec!(99), dec!(1)).unwrap();
        assert!(a >= Decimal::ZERO, "part_a should be non-negative: {a}");
        assert!(b >= Decimal::ZERO, "part_b should be non-negative: {b}");
        assert_eq!(a + b, dec!(0.016));
        assert_eq!(a, dec!(0.016));
        assert_eq!(b, dec!(0));

        // Symmetric negative rebate: -$0.016 split 99:1 keeps both parts non-positive and sums exactly.
        let (ra, rb) = split_fee_minor(dec!(-0.016), Currency::USD, dec!(99), dec!(1)).unwrap();
        assert!(
            ra <= Decimal::ZERO,
            "rebate part_a should be non-positive: {ra}"
        );
        assert!(
            rb <= Decimal::ZERO,
            "rebate part_b should be non-positive: {rb}"
        );
        assert_eq!(ra + rb, dec!(-0.016));
        assert_eq!(ra, dec!(-0.016));
        assert_eq!(rb, dec!(0));
    }

    #[test]
    fn split_fee_minor_supports_high_scale_currencies_without_false_overflow() {
        let high_scale = Currency::try_new("TOK", 20).unwrap();
        let (a, b) = split_fee_minor(dec!(0.10), high_scale, dec!(1), dec!(1)).unwrap();
        assert_eq!(a + b, dec!(0.10));
        assert_eq!(a, dec!(0.05));
        assert_eq!(b, dec!(0.05));
    }

    #[test]
    fn an_average_that_is_out_of_range_is_not_known() {
        let mut pos = Position::new("AAPL".parse().unwrap(), Currency::USD, Decimal::ONE);
        pos.lots.push(Lot {
            qty: Qty::new(dec!(100000000000000000000000000)),
            unit_cost: Price::try_new(dec!(100000000000000000000)).unwrap(),
            fee: Decimal::ZERO,
            opened_ts_ns: 0,
        });
        assert_eq!(pos.avg_unit_cost(), None);
    }
}
