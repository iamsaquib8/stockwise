//! Pure-`Decimal` trading cost models, statutory charge presets, and slippage.

use rust_decimal::{Decimal, RoundingStrategy};
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};
use stockwise_types::{Currency, InstrumentId, Money, Price, Qty, Side};

/// Brokerage per order: flat amount, percent of turnover, or the lower of both.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Brokerage {
    /// Fixed per-order fee in the instrument's quote currency.
    pub flat: Option<Decimal>,
    /// Percentage of order turnover (e.g. `0.03` means `0.03%`).
    #[serde(rename = "percent")]
    pub pct: Option<Decimal>,
}

impl Brokerage {
    /// Compute exact unrounded brokerage for non-negative `turnover` (returns `0` if `turnover <= 0`).
    #[must_use]
    pub fn on(&self, turnover: Decimal) -> Decimal {
        if turnover <= Decimal::ZERO {
            return Decimal::ZERO;
        }
        let pct_fee = self.pct.map(|p| turnover * p / dec!(100));
        match (self.flat, pct_fee) {
            (Some(f), Some(p)) => f.min(p),
            (Some(f), None) => f,
            (None, Some(p)) => p,
            (None, None) => Decimal::ZERO,
        }
    }
}

/// Exact `Decimal` itemized charges for a single order execution.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Charges {
    /// Broker commission.
    pub brokerage: Decimal,
    /// Securities Transaction Tax (NSE equity).
    pub stt: Decimal,
    /// Exchange transaction charge.
    pub exchange: Decimal,
    /// SEBI turnover fee.
    pub sebi: Decimal,
    /// Goods & Services Tax on brokerage + exchange + SEBI fees.
    pub gst: Decimal,
    /// Stamp duty (buy side).
    pub stamp: Decimal,
    /// Depository participant charge (sell side delivery).
    pub dp: Decimal,
}

impl Charges {
    /// Sum of all charge components.
    #[must_use]
    pub fn total(&self) -> Decimal {
        self.brokerage + self.stt + self.exchange + self.sebi + self.gst + self.stamp + self.dp
    }
}

/// Exact `Decimal` fee and slippage model. All percentage fields are expressed as percent of
/// turnover (e.g. `0.025` means `0.025%`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CostModel {
    /// Preset identifier (e.g. `"none"`, `"in-intraday"`, `"in-delivery"`, `"us-zero"`, `"crypto-bps"`).
    pub name: String,
    /// Brokerage commission schedule.
    pub brokerage: Brokerage,
    /// Buy-side STT percent.
    pub stt_buy_pct: Decimal,
    /// Sell-side STT percent.
    pub stt_sell_pct: Decimal,
    /// Exchange transaction charge percent.
    pub exchange_pct: Decimal,
    /// SEBI turnover fee percent (`₹10` per crore = `0.0001%`).
    pub sebi_pct: Decimal,
    /// Buy-side stamp duty percent.
    pub stamp_buy_pct: Decimal,
    /// GST percent applied to `brokerage + exchange + sebi`.
    pub gst_pct: Decimal,
    /// Flat DP charge per delivery sell order.
    pub dp_per_sell: Decimal,
    /// Adverse execution slippage in basis points (`1 bp = 0.01%`).
    pub slippage_bps: Decimal,
}

impl CostModel {
    /// Zero-cost, zero-slippage model.
    #[must_use]
    pub fn none() -> Self {
        Self {
            name: "none".into(),
            brokerage: Brokerage::default(),
            stt_buy_pct: Decimal::ZERO,
            stt_sell_pct: Decimal::ZERO,
            exchange_pct: Decimal::ZERO,
            sebi_pct: Decimal::ZERO,
            stamp_buy_pct: Decimal::ZERO,
            gst_pct: Decimal::ZERO,
            dp_per_sell: Decimal::ZERO,
            slippage_bps: Decimal::ZERO,
        }
    }

    /// NSE equity delivery preset (`₹20` or `0.1%`, STT `0.1%` both sides, stamp `0.015%` buy, DP `₹15.93` sell).
    #[must_use]
    pub fn in_delivery() -> Self {
        Self {
            name: "in-delivery".into(),
            brokerage: Brokerage {
                flat: Some(dec!(20)),
                pct: Some(dec!(0.1)),
            },
            stt_buy_pct: dec!(0.1),
            stt_sell_pct: dec!(0.1),
            exchange_pct: dec!(0.00297),
            sebi_pct: dec!(0.0001),
            stamp_buy_pct: dec!(0.015),
            gst_pct: dec!(18),
            dp_per_sell: dec!(15.93),
            slippage_bps: dec!(5),
        }
    }

    /// NSE equity intraday preset (`₹20` or `0.03%`, STT `0.025%` sell, stamp `0.003%` buy, GST `18%`).
    #[must_use]
    pub fn in_intraday() -> Self {
        Self {
            name: "in-intraday".into(),
            brokerage: Brokerage {
                flat: Some(dec!(20)),
                pct: Some(dec!(0.03)),
            },
            stt_buy_pct: Decimal::ZERO,
            stt_sell_pct: dec!(0.025),
            stamp_buy_pct: dec!(0.003),
            dp_per_sell: Decimal::ZERO,
            ..Self::in_delivery()
        }
    }

    /// Commission-free US equities preset with `5 bps` default slippage.
    #[must_use]
    pub fn us_zero() -> Self {
        Self {
            name: "us-zero".into(),
            slippage_bps: dec!(5),
            ..Self::none()
        }
    }

    /// Select the default statutory cost model for `instrument`:
    /// - Crypto (`BINANCE:*`, `COINBASE:*`, `*USDT`, `*-USD`) -> `crypto_bps(10)`
    /// - Indian equities/indices (`NSE:*`, `BSE:*`, `*.NS`, `*.BO`, `^NSEI`, `^BSESN`, ...) -> `in_delivery()`
    /// - Everything else (US equities/ETFs) -> `us_zero()`
    #[must_use]
    pub fn for_instrument(instrument: &InstrumentId) -> Self {
        let venue = instrument.venue();
        let sym = instrument.symbol();
        if venue == "BINANCE"
            || venue == "COINBASE"
            || sym.ends_with("USDT")
            || sym.ends_with("-USD")
        {
            Self::crypto_bps(dec!(10))
        } else if instrument.is_indian_market() {
            Self::in_delivery()
        } else {
            Self::us_zero()
        }
    }

    /// Flat basis-point taker/maker fee model for crypto venues (`10 bps` = `0.1%`).
    /// Negative `bps` models maker rebates.
    #[must_use]
    pub fn crypto_bps(bps: Decimal) -> Self {
        Self {
            name: "crypto-bps".into(),
            brokerage: Brokerage {
                flat: None,
                pct: Some(bps / dec!(100)),
            },
            slippage_bps: dec!(10),
            ..Self::none()
        }
    }

    /// Compute exact unrounded itemized charges for an aggregated order `turnover`.
    /// Returns zero charges when `turnover <= 0`.
    #[must_use]
    pub fn charges(&self, side: Side, turnover: Decimal) -> Charges {
        if turnover <= Decimal::ZERO {
            return Charges::default();
        }
        let pct = |rate: Decimal| turnover * rate / dec!(100);
        let brokerage = self.brokerage.on(turnover);
        let exchange = pct(self.exchange_pct);
        let sebi = pct(self.sebi_pct);
        let (stt, stamp, dp) = match side {
            Side::Buy => (
                pct(self.stt_buy_pct),
                pct(self.stamp_buy_pct),
                Decimal::ZERO,
            ),
            Side::Sell => (pct(self.stt_sell_pct), Decimal::ZERO, self.dp_per_sell),
        };
        let gst = (brokerage + exchange + sebi) * self.gst_pct / dec!(100);
        Charges {
            brokerage,
            stt,
            exchange,
            sebi,
            gst,
            stamp,
            dp,
        }
    }

    /// Compute exact total fees in `currency`, rounded half-away-from-zero
    /// (`RoundingStrategy::MidpointAwayFromZero`) to `currency.minor_scale()`.
    ///
    /// Assumes an aggregated order fill (flat brokerage and DP charges apply once per call).
    /// Returns zero scaled to `currency.minor_scale()` when `qty == 0`, `price <= 0`, or
    /// `multiplier <= 0`.
    #[must_use]
    pub fn compute_fees(
        &self,
        side: Side,
        price: Price,
        qty: Qty,
        multiplier: Decimal,
        currency: Currency,
    ) -> Money {
        let scale = currency.minor_scale();
        if qty.as_decimal().is_zero()
            || price.as_decimal() <= Decimal::ZERO
            || multiplier <= Decimal::ZERO
        {
            return Money::from_minor_i64(0, currency);
        }
        let turnover = price.as_decimal() * qty.as_decimal().abs() * multiplier;
        if turnover <= Decimal::ZERO {
            return Money::from_minor_i64(0, currency);
        }
        let total = self.charges(side, turnover).total();
        let mut rounded =
            total.round_dp_with_strategy(scale, RoundingStrategy::MidpointAwayFromZero);
        rounded.rescale(scale);
        Money::new(rounded, currency)
    }

    /// Apply adverse slippage to `price` based on `side`, rejecting `slippage_bps >= 10_000`
    /// on sell orders (which would produce a non-positive fill price).
    pub fn try_fill_price(&self, side: Side, price: Price) -> Option<Price> {
        let slip = self.slippage_bps.checked_div(dec!(10_000))?;
        let factor = match side {
            Side::Buy => Decimal::ONE.checked_add(slip)?,
            Side::Sell => Decimal::ONE.checked_sub(slip)?,
        };
        let adjusted = price.as_decimal().checked_mul(factor)?;
        Price::try_new(adjusted).ok()
    }

    /// Apply adverse slippage to `price` based on `side`.
    #[must_use]
    pub fn fill_price(&self, side: Side, price: Price) -> Decimal {
        let slip = self.slippage_bps / dec!(10_000);
        match side {
            Side::Buy => price.as_decimal() * (Decimal::ONE + slip),
            Side::Sell => price.as_decimal() * (Decimal::ONE - slip),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_intraday_exact_decimal_charges_and_rounding() {
        let m = CostModel::in_intraday();
        let px_buy = Price::try_new(dec!(1000)).unwrap();
        let qty = Qty::new(dec!(100));

        // Buy 100 @ 1000 => turnover 100,000
        let buy = m.charges(Side::Buy, dec!(100_000));
        assert_eq!(buy.brokerage, dec!(20));
        assert_eq!(buy.stt, dec!(0));
        assert_eq!(buy.exchange, dec!(2.97));
        assert_eq!(buy.sebi, dec!(0.10));
        assert_eq!(buy.gst, dec!(4.1526));
        assert_eq!(buy.stamp, dec!(3));
        assert_eq!(buy.dp, dec!(0));
        assert_eq!(buy.total(), dec!(30.2226));

        let buy_fee = m.compute_fees(Side::Buy, px_buy, qty, dec!(1), Currency::INR);
        assert_eq!(buy_fee, Money::new(dec!(30.22), Currency::INR));

        // Sell 100 @ 1010 => turnover 101,000
        let px_sell = Price::try_new(dec!(1010)).unwrap();
        let sell = m.charges(Side::Sell, dec!(101_000));
        assert_eq!(sell.brokerage, dec!(20));
        assert_eq!(sell.stt, dec!(25.25));
        assert_eq!(sell.exchange, dec!(2.9997));
        assert_eq!(sell.sebi, dec!(0.101));
        assert_eq!(sell.gst, dec!(4.158126));
        assert_eq!(sell.stamp, dec!(0));
        assert_eq!(sell.dp, dec!(0));
        assert_eq!(sell.total(), dec!(52.508826));

        let sell_fee = m.compute_fees(Side::Sell, px_sell, qty, dec!(1), Currency::INR);
        assert_eq!(sell_fee, Money::new(dec!(52.51), Currency::INR));
    }

    #[test]
    fn in_delivery_exact_decimal_worked_example() {
        let m = CostModel::in_delivery();
        let buy = m.charges(Side::Buy, dec!(100_000));
        assert_eq!(buy.stt, dec!(100));
        assert_eq!(buy.stamp, dec!(15));
        assert_eq!(buy.dp, dec!(0));
        assert_eq!(buy.total(), dec!(142.2226));
        assert_eq!(
            m.compute_fees(
                Side::Buy,
                Price::try_new(dec!(1000)).unwrap(),
                Qty::new(dec!(100)),
                dec!(1),
                Currency::INR,
            ),
            Money::new(dec!(142.22), Currency::INR)
        );

        let sell = m.charges(Side::Sell, dec!(110_000));
        assert_eq!(sell.stt, dec!(110));
        assert_eq!(sell.dp, dec!(15.93));
        assert_eq!(sell.total(), dec!(153.51486));
        assert_eq!(
            m.compute_fees(
                Side::Sell,
                Price::try_new(dec!(1100)).unwrap(),
                Qty::new(dec!(100)),
                dec!(1),
                Currency::INR,
            ),
            Money::new(dec!(153.51), Currency::INR)
        );
    }

    #[test]
    fn compute_fees_rounds_half_away_from_zero() {
        // 100 bps = 1%. 1.005 * 1 = 1.005 -> MidpointAwayFromZero => 1.01 (not 1.00 banker's).
        let m = CostModel::crypto_bps(dec!(100));
        let fee = m.compute_fees(
            Side::Buy,
            Price::try_new(dec!(100.5)).unwrap(),
            Qty::new(dec!(1)),
            dec!(1),
            Currency::USD,
        );
        assert_eq!(fee.amount, dec!(1.01));
        assert_eq!(fee.currency, Currency::USD);
    }

    #[test]
    fn us_zero_and_crypto_bps_and_slippage() {
        let us = CostModel::us_zero();
        let fee = us.compute_fees(
            Side::Sell,
            Price::try_new(dec!(200)).unwrap(),
            Qty::new(dec!(50)),
            dec!(1),
            Currency::USD,
        );
        assert_eq!(fee, Money::new(dec!(0.00), Currency::USD));
        assert_eq!(
            us.fill_price(Side::Buy, Price::try_new(dec!(100)).unwrap()),
            dec!(100.05)
        );
        assert_eq!(
            us.fill_price(Side::Sell, Price::try_new(dec!(100)).unwrap()),
            dec!(99.95)
        );

        let crypto = CostModel::crypto_bps(dec!(10));
        let crypto_fee = crypto.compute_fees(
            Side::Buy,
            Price::try_new(dec!(64000)).unwrap(),
            Qty::new(dec!(0.5)),
            dec!(1),
            Currency::USDT,
        );
        assert_eq!(crypto_fee, Money::new(dec!(32.00000000), Currency::USDT));
    }

    #[test]
    fn zero_qty_and_turnover_incur_no_fees_or_flat_brokerage() {
        let px = Price::try_new(dec!(1000)).unwrap();
        let zero_qty = Qty::new(dec!(0));

        // in_delivery sell must not charge dp_per_sell (15.93) on zero qty/turnover.
        let del = CostModel::in_delivery();
        assert_eq!(del.charges(Side::Sell, Decimal::ZERO), Charges::default());
        assert_eq!(
            del.compute_fees(Side::Sell, px, zero_qty, dec!(1), Currency::INR),
            Money::new(Decimal::ZERO, Currency::INR)
        );
        assert_eq!(
            del.compute_fees(
                Side::Sell,
                px,
                Qty::new(dec!(10)),
                Decimal::ZERO,
                Currency::INR
            ),
            Money::new(Decimal::ZERO, Currency::INR)
        );

        // Flat-only brokerage (pct = None) must return zero when turnover is zero.
        let flat_only = Brokerage {
            flat: Some(dec!(20)),
            pct: None,
        };
        assert_eq!(flat_only.on(Decimal::ZERO), Decimal::ZERO);
        assert_eq!(flat_only.on(dec!(1000)), dec!(20));

        let flat_model = CostModel {
            name: "flat-only".into(),
            brokerage: flat_only,
            ..CostModel::none()
        };
        assert_eq!(
            flat_model.compute_fees(Side::Buy, px, zero_qty, dec!(1), Currency::USD),
            Money::new(Decimal::ZERO, Currency::USD)
        );
        // Zero fee preserves currency minor scale for display formatting.
        assert_eq!(
            flat_model
                .compute_fees(Side::Buy, px, zero_qty, dec!(1), Currency::USD)
                .amount
                .scale(),
            Currency::USD.minor_scale()
        );
        // Negative turnover / multiplier yield zero charges instead of negative fees.
        assert_eq!(flat_only.on(dec!(-500)), Decimal::ZERO);
        assert_eq!(del.charges(Side::Sell, dec!(-500)).total(), Decimal::ZERO);
        assert_eq!(
            del.compute_fees(Side::Sell, px, Qty::new(dec!(10)), dec!(-1), Currency::INR),
            Money::from_minor_i64(0, Currency::INR)
        );
        // Extreme slippage on sell must be rejected by try_fill_price.
        let extreme = CostModel {
            slippage_bps: dec!(10_000),
            ..CostModel::none()
        };
        assert!(extreme.try_fill_price(Side::Sell, px).is_none());
        assert!(extreme.try_fill_price(Side::Buy, px).is_some());
    }

    #[test]
    fn cost_model_for_instrument_selects_market_preset() {
        assert_eq!(
            CostModel::for_instrument(&"NSE:RELIANCE".parse().unwrap()).name,
            "in-delivery"
        );
        assert_eq!(
            CostModel::for_instrument(&"TCS.NS".parse().unwrap()).name,
            "in-delivery"
        );
        assert_eq!(
            CostModel::for_instrument(&"500325.BO".parse().unwrap()).name,
            "in-delivery"
        );
        assert_eq!(
            CostModel::for_instrument(&"BINANCE:BTCUSDT".parse().unwrap()).name,
            "crypto-bps"
        );
        assert_eq!(
            CostModel::for_instrument(&"AAPL".parse().unwrap()).name,
            "us-zero"
        );
    }
}
