//! Pure-`Decimal` trading cost models, statutory charge presets, and slippage.

use rust_decimal::{Decimal, RoundingStrategy};
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};
use stockwise_types::{Currency, InstrumentId, Money, Price, Qty, Side};

/// Whose charges to use for Indian shares. It is a price list only: it names no exchange and no
/// login.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PriceList {
    /// No broker named: brokerage as many brokers charge it.
    #[default]
    Standard,
    /// <https://zerodha.com/charges>, read on 23 December 2026.
    Zerodha,
}

impl PriceList {
    /// Names [`Self::of_broker`] knows.
    pub const BROKERS: &'static [&'static str] = &["zerodha"];

    /// The price list of the broker called `name`.
    #[must_use]
    pub fn of_broker(name: &str) -> Option<Self> {
        name.trim()
            .eq_ignore_ascii_case("zerodha")
            .then_some(Self::Zerodha)
    }

    /// Exchange transaction charge in percent. BSE takes 375 rupees per crore since 1 December
    /// 2022, but more in some share groups, which the symbol does not tell. Source: Zerodha's
    /// price list, as above.
    fn exchange_pct(self, instrument: &InstrumentId) -> Decimal {
        // By the ticker its quotes come from, so that every name of a listing pays the same.
        let on_bse = instrument.yahoo_ticker().ends_with(".BO");
        match self {
            _ if on_bse => dec!(0.00375),
            Self::Standard => dec!(0.00297),
            Self::Zerodha => dec!(0.00307),
        }
    }
}

fn percent_of(amount: Decimal, rate: Decimal) -> Option<Decimal> {
    amount.checked_mul(rate)?.checked_div(Decimal::ONE_HUNDRED)
}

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
        self.checked_on(turnover).expect("brokerage overflow")
    }

    fn checked_on(&self, turnover: Decimal) -> Option<Decimal> {
        if turnover <= Decimal::ZERO {
            return Some(Decimal::ZERO);
        }
        let pct_fee = match self.pct {
            Some(p) => Some(percent_of(turnover, p)?),
            None => None,
        };
        Some(match (self.flat, pct_fee) {
            (Some(f), Some(p)) => f.min(p),
            (Some(f), None) => f,
            (None, Some(p)) => p,
            (None, None) => Decimal::ZERO,
        })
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
        self.checked_total().expect("charges overflow")
    }

    fn checked_total(&self) -> Option<Decimal> {
        [
            self.stt,
            self.exchange,
            self.sebi,
            self.gst,
            self.stamp,
            self.dp,
        ]
        .into_iter()
        .try_fold(self.brokerage, Decimal::checked_add)
    }
}

/// Pre-trade cost estimate for one order, from [`CostModel::estimate_order`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CostEstimate {
    /// Cost model used (Indian equities are priced as delivery unless intraday was chosen).
    pub model: String,
    /// Currency of every amount below.
    pub currency: Currency,
    /// Expected fill price: the limit price, or the reference price after slippage.
    pub fill_price: Decimal,
    /// Slippage cost against the reference price (zero for limit orders).
    pub slippage: Decimal,
    /// Itemised, unrounded charges for this order.
    pub charges: Charges,
    /// Total charges for this order, rounded as they are on a fill.
    pub fees: Decimal,
    /// Estimated charges to close the position again at `fill_price`.
    pub exit_fees: Decimal,
    /// Price at which closing recovers `fees + exit_fees`: above the fill for a buy, below it
    /// for a sell that opens a short. `None` when no price does, such as a small short whose
    /// charges exceed its proceeds.
    pub breakeven_price: Option<Decimal>,
}

/// Exact `Decimal` fee and slippage model. All percentage fields are expressed as percent of
/// turnover (e.g. `0.025` means `0.025%`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CostModel {
    /// Preset identifier (e.g. `"none"`, `"in-intraday"`, `"in-delivery"`, `"zerodha-delivery"`, `"us-zero"`, `"crypto-bps"`).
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

    /// Charges for an Indian share. Zerodha takes no brokerage on delivery, and `₹15.34` (GST
    /// included) for a delivery sell.
    fn indian(instrument: &InstrumentId, intraday: bool, prices: PriceList) -> Self {
        let model = match (prices, intraday) {
            (PriceList::Standard, false) => Self::in_delivery(),
            (PriceList::Standard, true) => Self::in_intraday(),
            (PriceList::Zerodha, false) => Self {
                name: "zerodha-delivery".into(),
                brokerage: Brokerage::default(),
                dp_per_sell: dec!(15.34),
                ..Self::in_delivery()
            },
            (PriceList::Zerodha, true) => Self {
                name: "zerodha-intraday".into(),
                ..Self::in_intraday()
            },
        };
        Self {
            exchange_pct: prices.exchange_pct(instrument),
            ..model
        }
    }

    /// The same charges at the exchange that lists `instrument`, for a test of several shares. Only
    /// the Indian models differ by exchange.
    #[must_use]
    pub fn for_listing(&self, instrument: &InstrumentId) -> Self {
        let prices = match self.name.as_str() {
            "in-delivery" | "in-intraday" => PriceList::Standard,
            "zerodha-delivery" | "zerodha-intraday" => PriceList::Zerodha,
            _ => return self.clone(),
        };
        Self {
            exchange_pct: prices.exchange_pct(instrument),
            ..self.clone()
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

    /// Assumed cost for exchanges with no preset of their own: 25 bps commission each way and
    /// `10 bps` slippage. It is not a broker's tariff and does not itemise local taxes.
    #[must_use]
    pub fn generic_bps() -> Self {
        Self {
            name: "generic-bps".into(),
            ..Self::crypto_bps(dec!(25))
        }
    }

    /// Select the cost model for `instrument`. `prices` matters for Indian ones only:
    /// - Crypto pairs (`BINANCE:*`, `COINBASE:*`, `*USDT`, `*-USD`, `BTC-EUR`) -> `crypto_bps(10)`
    /// - Indian equities/indices (`NSE:*`, `BSE:*`, `*.NS`, `*.BO`, `^NSEI`, `^BSESN`, ...) -> delivery, by `prices`
    /// - US equities, ETFs and indices -> `us_zero()`
    /// - Everything else -> `generic_bps()`
    #[must_use]
    pub fn for_instrument(instrument: &InstrumentId, prices: PriceList) -> Self {
        if instrument.is_crypto_pair() {
            Self::crypto_bps(dec!(10))
        } else if instrument.is_indian_market() {
            Self::indian(instrument, false, prices)
        } else if instrument.is_us_listing() {
            Self::us_zero()
        } else {
            Self::generic_bps()
        }
    }

    /// Cost model for one order: [`Self::for_instrument`], or the intraday one when `intraday`
    /// is set. Returns `None` for `intraday` on an instrument that is not an Indian one.
    #[must_use]
    pub fn for_order(instrument: &InstrumentId, intraday: bool, prices: PriceList) -> Option<Self> {
        if !intraday {
            return Some(Self::for_instrument(instrument, prices));
        }
        (instrument.is_indian_market() && !instrument.is_crypto_pair())
            .then(|| Self::indian(instrument, true, prices))
    }

    /// Whether these are Indian intraday charges, of any broker.
    #[must_use]
    pub fn is_intraday(&self) -> bool {
        matches!(self.name.as_str(), "in-intraday" | "zerodha-intraday")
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
        self.checked_charges(side, turnover)
            .expect("charges overflow")
    }

    fn checked_charges(&self, side: Side, turnover: Decimal) -> Option<Charges> {
        if turnover <= Decimal::ZERO {
            return Some(Charges::default());
        }
        let pct = |rate: Decimal| percent_of(turnover, rate);
        let brokerage = self.brokerage.checked_on(turnover)?;
        let exchange = pct(self.exchange_pct)?;
        let sebi = pct(self.sebi_pct)?;
        let (stt, stamp, dp) = match side {
            Side::Buy => (
                pct(self.stt_buy_pct)?,
                pct(self.stamp_buy_pct)?,
                Decimal::ZERO,
            ),
            Side::Sell => (pct(self.stt_sell_pct)?, Decimal::ZERO, self.dp_per_sell),
        };
        let gst = percent_of(
            brokerage.checked_add(exchange)?.checked_add(sebi)?,
            self.gst_pct,
        )?;
        Some(Charges {
            brokerage,
            stt,
            exchange,
            sebi,
            gst,
            stamp,
            dp,
        })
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
        self.checked_fees(side, price, qty, multiplier, currency)
            .expect("fee overflow")
    }

    /// Same as [`Self::compute_fees`], or `None` when the arithmetic overflows.
    pub(crate) fn checked_fees(
        &self,
        side: Side,
        price: Price,
        qty: Qty,
        multiplier: Decimal,
        currency: Currency,
    ) -> Option<Money> {
        let scale = currency.minor_scale();
        if qty.as_decimal().is_zero()
            || price.as_decimal() <= Decimal::ZERO
            || multiplier <= Decimal::ZERO
        {
            return Some(Money::from_minor_i64(0, currency));
        }
        let turnover = price
            .as_decimal()
            .checked_mul(qty.as_decimal().abs())?
            .checked_mul(multiplier)?;
        if turnover <= Decimal::ZERO {
            return Some(Money::from_minor_i64(0, currency));
        }
        let total = self.checked_charges(side, turnover)?.checked_total()?;
        let mut rounded =
            total.round_dp_with_strategy(scale, RoundingStrategy::MidpointAwayFromZero);
        rounded.rescale(scale);
        Some(Money::new(rounded, currency))
    }

    /// The most that `budget` buys at `price`, fees included, in steps of `step`.
    pub(crate) fn affordable(
        &self,
        budget: Decimal,
        price: Price,
        step: Decimal,
        currency: Currency,
    ) -> Option<Qty> {
        let fits = |units: Decimal| -> Option<bool> {
            let qty = units.checked_mul(step)?;
            let fee = self.checked_fees(Side::Buy, price, Qty::new(qty), Decimal::ONE, currency)?;
            let cost = qty.checked_mul(price.as_decimal())?;
            Some(cost.checked_add(fee.amount)? <= budget)
        };
        // What cannot be computed does not fit either.
        let fits = |units: Decimal| fits(units).unwrap_or(false);
        // The cost grows with the order, so the largest order that fits can be searched for. A rebate
        // pays for more than the price alone would allow.
        let unit = price.as_decimal().checked_mul(step)?;
        let (mut low, mut high) = (Decimal::ZERO, budget.checked_div(unit)?.floor());
        while high > low && fits(high) {
            low = high;
            high = high
                .checked_mul(Decimal::TWO)
                .and_then(|units| units.checked_add(Decimal::ONE))
                .unwrap_or(high);
        }
        while low < high {
            let mid = low.checked_add(((high - low) / Decimal::TWO).ceil())?;
            if fits(mid) {
                low = mid;
            } else {
                high = mid - Decimal::ONE;
            }
        }
        Some(Qty::new(low.checked_mul(step)?))
    }

    /// Estimate the full cost of an order before it is sent. Slippage applies to market orders
    /// only. Returns `None` when `qty` is not positive or the arithmetic overflows.
    #[must_use]
    pub fn estimate_order(
        &self,
        side: Side,
        price: Price,
        qty: Qty,
        currency: Currency,
        is_market: bool,
    ) -> Option<CostEstimate> {
        let q = qty.as_decimal();
        if q <= Decimal::ZERO {
            return None;
        }
        let fill = if is_market {
            self.try_fill_price(side, price)?
        } else {
            price
        };
        let fill_price = fill.as_decimal();
        let turnover = fill_price.checked_mul(q)?;
        let slippage = fill_price
            .checked_sub(price.as_decimal())?
            .abs()
            .checked_mul(q)?;
        let exit_side = match side {
            Side::Buy => Side::Sell,
            Side::Sell => Side::Buy,
        };
        let fees = self
            .checked_fees(side, fill, qty, Decimal::ONE, currency)?
            .amount;
        let exit_fees_at = |price: Price| {
            Some(
                self.checked_fees(exit_side, price, qty, Decimal::ONE, currency)?
                    .amount,
            )
        };
        let exit_fees = exit_fees_at(fill)?;
        // Two digits finer than the price itself, so sub-cent coins keep a usable value.
        let scale = currency
            .minor_scale()
            .max(price.as_decimal().normalize().scale())
            .saturating_add(2)
            .min(Decimal::MAX_SCALE);
        let price_covering = |exit_fees: Decimal| {
            let per_unit = fees.checked_add(exit_fees)?.checked_div(q)?;
            Some(match side {
                Side::Buy => fill_price
                    .checked_add(per_unit)?
                    .round_dp_with_strategy(scale, RoundingStrategy::ToPositiveInfinity),
                Side::Sell => fill_price
                    .checked_sub(per_unit)?
                    .round_dp_with_strategy(scale, RoundingStrategy::ToNegativeInfinity),
            })
        };
        // The exit fee depends on the closing price itself, so repeat until it settles.
        let mut candidate = price_covering(exit_fees)?;
        let mut breakeven_price = None;
        for _ in 0..64 {
            // Fees above a short's whole proceeds leave no positive price to buy back at.
            let Ok(close) = Price::try_new(candidate) else {
                break;
            };
            let Some(next) = exit_fees_at(close).and_then(&price_covering) else {
                break;
            };
            // A short's fee falls with its price, so stop at the lower price, which still covers it.
            if next == candidate || (side == Side::Sell && next > candidate) {
                breakeven_price = Some(candidate.normalize());
                break;
            }
            candidate = next;
        }
        Some(CostEstimate {
            model: self.name.clone(),
            currency,
            fill_price: fill_price.normalize(),
            slippage: slippage.normalize(),
            charges: self.checked_charges(side, turnover)?,
            fees,
            exit_fees,
            breakeven_price,
        })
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
    fn the_most_a_budget_buys_counts_charges_and_rebates_and_never_panics() {
        let most = |model: &CostModel, budget: Decimal, price: Decimal, step: Decimal| {
            let price = Price::try_new(price).unwrap();
            model.affordable(budget, price, step, Currency::USD)
        };
        let whole = |model: &CostModel, budget| {
            most(model, budget, dec!(1), dec!(1)).map(|qty| qty.as_decimal())
        };
        assert_eq!(whole(&CostModel::none(), dec!(100000)), Some(dec!(100000)));
        assert_eq!(
            whole(&CostModel::crypto_bps(dec!(10)), dec!(100000)),
            Some(dec!(99900))
        );
        // 100,100 cost 100,100 less a rebate of 100.10.
        assert_eq!(
            whole(&CostModel::crypto_bps(dec!(-10)), dec!(100000)),
            Some(dec!(100100))
        );
        for step in [dec!(1), dec!(0.00000001)] {
            for price in [dec!(0.00000001), dec!(1), Decimal::MAX] {
                let _ = most(&CostModel::in_delivery(), Decimal::MAX, price, step);
                let _ = most(&CostModel::crypto_bps(dec!(-10)), Decimal::MAX, price, step);
            }
        }
    }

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
    fn estimate_order_matches_fill_fees_and_breaks_even_after_round_trip() {
        let m = CostModel::in_delivery();
        let qty = Qty::new(dec!(100));
        let px = Price::try_new(dec!(1000)).unwrap();

        // Limit buy: no slippage; 142.22 to buy + 143.15 to sell at the same price.
        let limit = m
            .estimate_order(Side::Buy, px, qty, Currency::INR, false)
            .unwrap();
        assert_eq!(limit.fill_price, dec!(1000));
        assert_eq!(limit.slippage, dec!(0));
        assert_eq!(limit.fees, dec!(142.22));
        assert_eq!(limit.charges.stt, dec!(100));
        // Sell 100,000: 20 + 100 + 2.97 + 0.10 + 4.1526 GST + 15.93 DP = 143.1526.
        assert_eq!(limit.exit_fees, dec!(143.15));
        // Selling at the breakeven costs 143.45, not 143.15: 1000 + (142.22 + 143.45) / 100.
        assert_eq!(limit.breakeven_price, Some(dec!(1002.8567)));
        let net = |est: &CostEstimate, exit: Side| {
            let at = est.breakeven_price.unwrap();
            let close = Price::try_new(at).unwrap();
            let fee = m.compute_fees(exit, close, qty, dec!(1), Currency::INR);
            let gross = (at - est.fill_price).abs() * qty.as_decimal();
            gross - est.fees - fee.amount
        };
        assert_eq!(net(&limit, Side::Sell), dec!(0));

        // Market buy: 5 bps adverse, and fees equal those of the resulting fill.
        let market = m
            .estimate_order(Side::Buy, px, qty, Currency::INR, true)
            .unwrap();
        assert_eq!(market.fill_price, dec!(1000.5));
        assert_eq!(market.slippage, dec!(50));
        let fill = m.try_fill_price(Side::Buy, px).unwrap();
        assert_eq!(
            market.fees,
            m.compute_fees(Side::Buy, fill, qty, dec!(1), Currency::INR)
                .amount
        );

        // A short breaks even below its entry.
        let short = m
            .estimate_order(Side::Sell, px, qty, Currency::INR, false)
            .unwrap();
        assert_eq!(short.breakeven_price, Some(dec!(997.1463)));
        let left = net(&short, Side::Buy);
        assert!(left >= dec!(0) && left < dec!(1), "{left}");

        // Sub-cent coin: the breakeven must not round up to a whole cent.
        let coin = CostModel::crypto_bps(dec!(10))
            .estimate_order(
                Side::Buy,
                Price::try_new(dec!(0.00001234)).unwrap(),
                Qty::new(dec!(100_000_000)),
                Currency::USD,
                false,
            )
            .unwrap();
        let coin_breakeven = coin.breakeven_price.unwrap();
        assert!(coin_breakeven > dec!(0.00001234) && coin_breakeven < dec!(0.0000124));

        assert!(
            m.estimate_order(Side::Buy, px, Qty::new(dec!(0)), Currency::INR, false)
                .is_none()
        );
        // No price breaks even: a 10-rupee short pays more than that in charges, and a 100%
        // closing fee takes everything. The rest of the estimate still stands.
        let cheap = Price::try_new(dec!(1)).unwrap();
        let small = m
            .estimate_order(Side::Sell, cheap, Qty::new(dec!(10)), Currency::INR, false)
            .unwrap();
        assert!(small.fees > dec!(10));
        assert_eq!(small.breakeven_price, None);
        let hundred = Price::try_new(dec!(100)).unwrap();
        for bps in [dec!(10_000), dec!(1_000_000)] {
            let all = CostModel::crypto_bps(bps)
                .estimate_order(Side::Buy, hundred, Qty::new(dec!(1)), Currency::USD, false)
                .unwrap();
            assert_eq!(all.breakeven_price, None);
        }
        // Overflow is reported, not a panic: in the fee, and in the per-unit cost.
        let max = Price::try_new(Decimal::MAX).unwrap();
        assert!(
            CostModel::crypto_bps(dec!(1000))
                .estimate_order(Side::Buy, max, Qty::new(dec!(1)), Currency::USD, false)
                .is_none()
        );
        let dust = Qty::new(Decimal::new(1, 28));
        assert!(
            m.estimate_order(Side::Buy, px, dust, Currency::INR, false)
                .is_none()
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
            CostModel::for_instrument(&"NSE:RELIANCE".parse().unwrap(), PriceList::Standard).name,
            "in-delivery"
        );
        assert_eq!(
            CostModel::for_instrument(&"TCS.NS".parse().unwrap(), PriceList::Standard).name,
            "in-delivery"
        );
        assert_eq!(
            CostModel::for_instrument(&"500325.BO".parse().unwrap(), PriceList::Standard).name,
            "in-delivery"
        );
        assert_eq!(
            CostModel::for_instrument(&"BINANCE:BTCUSDT".parse().unwrap(), PriceList::Standard)
                .name,
            "crypto-bps"
        );
        assert_eq!(
            CostModel::for_instrument(&"AAPL".parse().unwrap(), PriceList::Standard).name,
            "us-zero"
        );
    }

    #[test]
    fn zerodha_charges_match_its_price_list() {
        let total = |symbol: &str, intraday, side| {
            CostModel::for_order(&symbol.parse().unwrap(), intraday, PriceList::Zerodha)
                .unwrap()
                .charges(side, dec!(100_000))
                .total()
        };
        // Per 100,000: STT 100, stamp 15, exchange 3.07 (BSE 3.75), SEBI 0.10, GST 18% of the
        // last two and of brokerage, depository 15.34.
        assert_eq!(total("NSE:INFY", false, Side::Buy), dec!(118.7406));
        assert_eq!(total("NSE:INFY", false, Side::Sell), dec!(119.0806));
        assert_eq!(total("BSE:SBIN", false, Side::Buy), dec!(119.543));
        // Intraday: brokerage 20, STT 25 on the sell, stamp 3 on the buy.
        assert_eq!(total("NSE:INFY", true, Side::Buy), dec!(30.3406));
        assert_eq!(total("NSE:INFY", true, Side::Sell), dec!(52.3406));
        // Every way to write a listing.
        for (names, buy) in [
            (
                ["NSE:INFY", "NSE_EQ:INFY", "INFY.NS", "BSE:INFY.NS"],
                dec!(118.7406),
            ),
            (
                ["BSE:INFY", "BSE_EQ:INFY", "500209.BO", "NSE:INFY.BO"],
                dec!(119.543),
            ),
        ] {
            for name in names {
                assert_eq!(total(name, false, Side::Buy), buy, "{name}");
            }
        }
        // The order in the plan: 10 INFY at 1,106.
        let infy = "INFY.NS".parse().unwrap();
        let fee = |prices| {
            let model = CostModel::for_instrument(&infy, prices);
            let price = Price::try_new(dec!(1106)).unwrap();
            let qty = Qty::new(dec!(10));
            model
                .compute_fees(Side::Buy, price, qty, dec!(1), Currency::INR)
                .amount
        };
        assert_eq!(fee(PriceList::Zerodha), dec!(13.13));
        assert_eq!(fee(PriceList::Standard), dec!(26.17));
    }

    #[test]
    fn a_broker_changes_only_the_charges_of_indian_shares() {
        assert_eq!(PriceList::of_broker(" Zerodha "), Some(PriceList::Zerodha));
        assert!(PriceList::of_broker("zerodah").is_none() && PriceList::of_broker("").is_none());
        for name in PriceList::BROKERS {
            assert!(PriceList::of_broker(name).is_some(), "{name}");
        }
        for sym in ["AAPL", "BINANCE:BTCUSDT", "SAP.DE", "^GSPC"] {
            let id = sym.parse().unwrap();
            let [standard, zerodha] = [PriceList::Standard, PriceList::Zerodha]
                .map(|prices| CostModel::for_instrument(&id, prices));
            assert_eq!(standard, zerodha, "{sym}");
            assert!(CostModel::for_order(&id, true, PriceList::Zerodha).is_none());
        }
    }

    #[test]
    fn bse_has_its_own_exchange_charge() {
        for prices in [PriceList::Standard, PriceList::Zerodha] {
            for intraday in [false, true] {
                let of = |sym: &str| {
                    CostModel::for_order(&sym.parse().unwrap(), intraday, prices).unwrap()
                };
                let (nse, bse) = (of("INFY.NS"), of("500209.BO"));
                assert_eq!(bse.exchange_pct, dec!(0.00375));
                assert_eq!(bse.is_intraday(), intraday);
                // In a test of several shares each pays its own exchange, whichever comes first.
                assert_eq!(nse.for_listing(&"BSE:INFY".parse().unwrap()), bse);
                assert_eq!(bse.for_listing(&"NSE:INFY".parse().unwrap()), nse);
            }
        }
        let nse = CostModel::for_instrument(&"NSE:INFY".parse().unwrap(), PriceList::Standard);
        assert_eq!(nse, CostModel::in_delivery());
        let us = CostModel::us_zero();
        assert_eq!(us.for_listing(&"500209.BO".parse().unwrap()), us);
    }

    #[test]
    fn for_order_offers_intraday_only_for_indian_instruments() {
        let name = |sym: &str, intraday| {
            CostModel::for_order(&sym.parse().unwrap(), intraday, PriceList::Standard)
                .map(|m| m.name)
        };
        for sym in ["NSE:RELIANCE", "TCS.NS", "500325.BO"] {
            assert_eq!(name(sym, true).as_deref(), Some("in-intraday"));
            assert_eq!(name(sym, false).as_deref(), Some("in-delivery"));
        }
        for sym in ["AAPL", "BINANCE:BTCUSDT", "BTC-USD"] {
            assert_eq!(name(sym, true), None);
            assert!(name(sym, false).is_some());
        }
    }
    #[test]
    fn other_exchanges_are_not_priced_as_free() {
        let model =
            |sym: &str| CostModel::for_instrument(&sym.parse().unwrap(), PriceList::Standard);
        for sym in [
            "SAP.DE",
            "HKEX:700",
            "TSX:RCI.B",
            "TSX:DLR.U",
            "VWRL.L",
            "GC=F",
        ] {
            assert_eq!(model(sym).name, "generic-bps", "{sym}");
        }
        assert_eq!(
            model("SAP.DE").charges(Side::Buy, dec!(1000)).total(),
            dec!(2.5)
        );
        assert_eq!(model("BTC-EUR").name, "crypto-bps");
        assert_eq!(model("NSE_EQ:TCS").name, "in-delivery");
        for sym in ["BRK.B", "^GSPC"] {
            assert_eq!(model(sym).name, "us-zero", "{sym}");
        }
        assert!(
            CostModel::for_order(&"SAP.DE".parse().unwrap(), true, PriceList::Standard).is_none()
        );
    }
}
