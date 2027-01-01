//! Pure-`Decimal` trading cost models, statutory charge presets, and slippage.

use crate::short::ShortTerms;
use crate::volume::OrderSize;
use rust_decimal::{Decimal, RoundingStrategy};
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::BTreeMap;
use stockwise_types::{Currency, InstrumentId, Money, Price, Qty, Side};

/// Name of [`CostModel::uk_shares`].
const UK_SHARES: &str = "uk-shares";

fn percent_of(amount: Decimal, rate: Decimal) -> Option<Decimal> {
    amount.checked_mul(rate)?.checked_div(Decimal::ONE_HUNDRED)
}

/// Brokerage per order: flat amount, percent of turnover, or the lower of both, and at least the smallest
/// one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Brokerage {
    /// Fixed per-order fee in the instrument's quote currency.
    pub flat: Option<Decimal>,
    /// Percentage of order turnover (e.g. `0.03` means `0.03%`).
    #[serde(rename = "percent")]
    pub pct: Option<Decimal>,
    /// The smallest brokerage of an order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub least: Option<Least>,
}

/// The smallest brokerage of an order: `flat`, or `pct` percent of a small order when that is less.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Least {
    /// Amount in the instrument's quote currency.
    pub flat: Decimal,
    /// Percentage of order turnover.
    #[serde(rename = "percent")]
    pub pct: Decimal,
}

/// A lower depository charge for small sales.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmallSale {
    /// Sales of less than this pay `dp`.
    pub under: Decimal,
    /// What they pay instead of [`CostModel::dp_per_sell`].
    pub dp: Decimal,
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
        let fee = match (self.flat, pct_fee) {
            (Some(f), Some(p)) => f.min(p),
            (Some(f), None) => f,
            (None, Some(p)) => p,
            (None, None) => Decimal::ZERO,
        };
        Some(match self.least {
            Some(least) => fee.max(least.flat.min(percent_of(turnover, least.pct)?)),
            None => fee,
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
    /// Stamp duty of India or the UK (buy side).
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
    /// The part of `slippage` that comes from the size of the order. `None` when it is not known how
    /// much is traded, and for limit orders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_cost: Option<Decimal>,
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
    /// [`CostModel::assumption`] for a buy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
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
    /// Small sales that pay a lower DP charge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dp_small_sale: Option<SmallSale>,
    /// Adverse execution slippage in basis points (`1 bp = 0.01%`).
    pub slippage_bps: Decimal,
    /// What the size of a paper order adds to the slippage. `None` when size does not count or cannot be
    /// judged; a backtest has [`crate::FillModel`] for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<OrderSize>,
    /// Set for a backtest of a strategy that sells short, see [`crate::TomlStrategySpec::config`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short: Option<ShortTerms>,
    /// The exchange charge from a day on. [`Self::at`] settles it when an order is placed, so the charges
    /// saved with an order never have it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exchange_change: Option<ExchangeChange>,
    /// The instruments of a backtest that pay other charges than these, each with its own model. [`Self::of`]
    /// looks them up. Empty everywhere else.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub others: BTreeMap<InstrumentId, CostModel>,
}

/// A new exchange charge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExchangeChange {
    /// The first moment it counts, in UTC nanoseconds.
    pub from_ns: i64,
    /// Percent of turnover, instead of [`CostModel::exchange_pct`].
    pub pct: Decimal,
}

/// 1 January 2027 in India, from which BSE takes 300 and no longer 375 rupees per crore on each side. BSE's
/// notice 20261217-21 names groups A, B, E, F, FC, G, GC, NS, NT, W and T, and changes no other one.
const BSE_2027: ExchangeChange = ExchangeChange {
    from_ns: 1_798_741_800 * 1_000_000_000,
    pct: dec!(0.003),
};

/// Whose charges a trade pays: the `charges` setting. Every order and backtest asks this for its
/// cost model, so that the same trade costs the same in all of them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PriceList {
    /// The preset of each market, from [`CostModel::for_instrument`].
    #[default]
    Usual,
    /// Zerodha's price list for NSE and BSE. It sells nothing else, so other markets keep theirs.
    Zerodha,
    /// Groww's price list for NSE and BSE. Other markets keep theirs.
    Groww,
}

impl PriceList {
    /// The charges of a trade in `instrument`, as delivery for an Indian share.
    #[must_use]
    pub fn for_instrument(self, instrument: &InstrumentId) -> CostModel {
        self.for_order(instrument, false)
            .unwrap_or_else(|| CostModel::for_instrument(instrument))
    }

    /// The charges of one order. `None` for `intraday` on an instrument that is not an Indian one.
    #[must_use]
    pub fn for_order(self, instrument: &InstrumentId, intraday: bool) -> Option<CostModel> {
        match self {
            Self::Usual => None,
            Self::Zerodha => CostModel::zerodha(instrument, intraday),
            Self::Groww => CostModel::groww(instrument, intraday),
        }
        .or_else(|| CostModel::for_order(instrument, intraday))
    }

    /// The charges and the currency of `ids` in one backtest, or why they cannot be in one. Instruments that
    /// pay other charges than the first one are in [`CostModel::others`]. Those whose currency only the price
    /// feed knows are left out until it has named it; `None` when that is all of them.
    pub fn for_all(
        self,
        ids: &[InstrumentId],
        fallback: Currency,
    ) -> Result<Option<(CostModel, Currency)>, String> {
        let mut known = ids
            .iter()
            .filter(|id| !id.currency_from_feed() || id.unit().is_some())
            .map(|id| (id, self.for_instrument(id), id.infer_currency(fallback)));
        let Some((first, mut model, currency)) = known.next() else {
            return Ok(None);
        };
        for (id, other, ccy) in known {
            if ccy != currency {
                return Err(format!(
                    "cannot mix currencies in one backtest (`{first}` trades in {}, `{id}` in {}), because one \
                     account holds one currency; run a separate backtest for each currency",
                    currency.code(),
                    ccy.code(),
                ));
            }
            if other != model.of(first) {
                model.others.insert(id.clone(), other);
            }
        }
        Ok(Some((model, currency)))
    }
}

/// What the exchange of an Indian share takes, in percent of each trade, with its investor protection
/// fund, and what it takes from a later day on. `None` for any other listing. BSE takes more in some share
/// groups, which the symbol does not tell.
fn exchange_charge(instrument: &InstrumentId) -> Option<(Decimal, Option<ExchangeChange>)> {
    if !instrument.is_indian_market() {
        return None;
    }
    let name = instrument.canonical();
    let symbol = name.symbol();
    let bse =
        symbol.ends_with(".BO") || symbol.starts_with("^BSE") || name.venue().starts_with("BSE");
    Some(if bse {
        (dec!(0.00375), Some(BSE_2027))
    } else {
        (dec!(0.00307), None)
    })
}

/// The most that `budget` buys at `price` in steps of `step`, with what `fee` says that a quantity costs.
pub(crate) fn most_payable(
    budget: Decimal,
    price: Price,
    step: Decimal,
    fee: impl Fn(Qty) -> Option<Money>,
) -> Option<Qty> {
    let fits = |units: Decimal| -> Option<bool> {
        let qty = units.checked_mul(step)?;
        let cost = qty.checked_mul(price.as_decimal())?;
        Some(cost.checked_add(fee(Qty::new(qty))?.amount)? <= budget)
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

impl CostModel {
    /// The charges of `instrument`.
    #[must_use]
    pub fn of(&self, instrument: &InstrumentId) -> Self {
        Self {
            short: self.short,
            others: BTreeMap::new(),
            ..self.others.get(instrument).unwrap_or(self).clone()
        }
    }

    /// This model and those of [`Self::others`], each one once.
    #[must_use]
    pub fn each(&self) -> Vec<&Self> {
        let mut all = vec![self];
        for other in self.others.values() {
            if !all.contains(&other) {
                all.push(other);
            }
        }
        all
    }

    /// The names in [`Self::each`], such as `us-zero and crypto-bps`.
    #[must_use]
    pub fn names(&self) -> String {
        let mut names: Vec<&str> = Vec::new();
        for model in self.each() {
            if !names.contains(&model.name.as_str()) {
                names.push(&model.name);
            }
        }
        names.join(" and ")
    }

    /// The charges of an order placed at `ns`: those that count on that day, whatever comes later.
    #[must_use]
    pub fn at(&self, ns: i64) -> Self {
        let changed = self.exchange_change.filter(|new| ns >= new.from_ns);
        Self {
            exchange_pct: changed.map_or(self.exchange_pct, |new| new.pct),
            exchange_change: None,
            ..self.clone()
        }
    }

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
            dp_small_sale: None,
            slippage_bps: Decimal::ZERO,
            size: None,
            short: None,
            exchange_change: None,
            others: BTreeMap::new(),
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
                least: None,
            },
            stt_buy_pct: dec!(0.1),
            stt_sell_pct: dec!(0.1),
            exchange_pct: dec!(0.00297),
            sebi_pct: dec!(0.0001),
            stamp_buy_pct: dec!(0.015),
            gst_pct: dec!(18),
            dp_per_sell: dec!(15.93),
            dp_small_sale: None,
            slippage_bps: dec!(5),
            size: None,
            short: None,
            exchange_change: None,
            others: BTreeMap::new(),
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
                least: None,
            },
            stt_buy_pct: Decimal::ZERO,
            stt_sell_pct: dec!(0.025),
            stamp_buy_pct: dec!(0.003),
            dp_per_sell: Decimal::ZERO,
            ..Self::in_delivery()
        }
    }

    /// Zerodha's charges for a share on NSE or BSE, or `None` for any other listing. Rates from
    /// <https://zerodha.com/charges>, read on 23 December 2026: no brokerage on delivery, `₹20`
    /// or `0.03%` intraday, and `₹15.34` (GST included) for a delivery sell. BSE charges more in
    /// some share groups, which the symbol does not tell.
    #[must_use]
    pub fn zerodha(instrument: &InstrumentId, intraday: bool) -> Option<Self> {
        let (exchange_pct, exchange_change) = exchange_charge(instrument)?;
        Some(if intraday {
            Self {
                name: "zerodha-intraday".into(),
                exchange_pct,
                exchange_change,
                ..Self::in_intraday()
            }
        } else {
            Self {
                name: "zerodha-delivery".into(),
                brokerage: Brokerage::default(),
                exchange_pct,
                exchange_change,
                dp_per_sell: dec!(15.34),
                ..Self::in_delivery()
            }
        })
    }

    /// Groww's charges for a share on NSE or BSE, or `None` for any other listing. Read on
    /// 26 December 2026 from <https://groww.in/pricing> and, for what that page leaves open, from
    /// <https://groww.in/help/brokerage-and-taxes/charges-for-delivery/what-are-the-different-charges-mentioned-in-the-report>:
    ///
    /// - Brokerage on delivery and intraday alike: `₹20` or `0.1%`, whichever is lower, but at least `₹5`,
    ///   or `2.5%` of an order for which that is less.
    /// - Each delivery sell: `₹3.50` for the depository and `₹16.50` for Groww, `₹23.60` with GST. Under
    ///   `₹100` only the depository's part, `₹4.13` with GST. CDSL names the same `₹3.50` on
    ///   <https://www.cdslindia.com/DP/CurrentDPs.html>. Women who are first holders pay `₹0.25` less;
    ///   that is not counted.
    /// - NSE takes `0.00307%`. The help page splits it into `0.00297%` and `0.0001%` for the investor
    ///   protection fund. The price page names the whole and the fund, which is not added a second time.
    #[must_use]
    pub fn groww(instrument: &InstrumentId, intraday: bool) -> Option<Self> {
        let (exchange_pct, exchange_change) = exchange_charge(instrument)?;
        let brokerage = Brokerage {
            flat: Some(dec!(20)),
            pct: Some(dec!(0.1)),
            least: Some(Least {
                flat: dec!(5),
                pct: dec!(2.5),
            }),
        };
        Some(if intraday {
            Self {
                name: "groww-intraday".into(),
                brokerage,
                exchange_pct,
                exchange_change,
                ..Self::in_intraday()
            }
        } else {
            Self {
                name: "groww-delivery".into(),
                brokerage,
                exchange_pct,
                exchange_change,
                dp_per_sell: dec!(23.60),
                dp_small_sale: Some(SmallSale {
                    under: dec!(100),
                    dp: dec!(4.13),
                }),
                ..Self::in_delivery()
            }
        })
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

    /// What the charges of a buy take for granted because the symbol does not tell, for the user to
    /// read.
    #[must_use]
    pub fn assumption(&self) -> Option<&'static str> {
        (self.name == UK_SHARES).then_some(
            "0.5% UK stamp duty is counted. ETFs, AIM shares, companies first listed since 27 November 2025 and most foreign companies pay none, which the symbol does not tell",
        )
    }

    /// [`Self::generic_bps`] and the UK's stamp duty (Stamp Duty Reserve Tax) for a listing in London:
    /// 0.5% of what a buyer pays, to the nearest penny, and nothing on a sale. Rules read on
    /// 26 December 2026:
    ///
    /// - The rate: <https://www.gov.uk/tax-buy-shares/buy-shares-electronically> and
    ///   <https://www.gov.uk/hmrc-internal-manuals/stamp-taxes-shares-manual/stsm031010>
    /// - Rounding: <https://www.gov.uk/hmrc-internal-manuals/stamp-taxes-shares-manual/stsm031070>
    ///
    /// These pay none. The symbol does not tell them apart, so [`Self::assumption`] names them:
    ///
    /// - ETFs that are UCITS funds:
    ///   <https://www.gov.uk/hmrc-internal-manuals/stamp-taxes-shares-manual/stsm101060>
    /// - Shares that trade only on a growth market such as AIM:
    ///   <https://www.gov.uk/hmrc-internal-manuals/stamp-taxes-shares-manual/stsm041270>
    /// - Companies first listed since 27 November 2025, for three years:
    ///   <https://www.gov.uk/hmrc-internal-manuals/stamp-taxes-shares-manual/stsm042600>
    /// - Foreign companies without a share register in the UK:
    ///   <https://www.gov.uk/hmrc-internal-manuals/stamp-taxes-shares-manual/stsm041080>
    #[must_use]
    pub fn uk_shares() -> Self {
        Self {
            name: UK_SHARES.into(),
            stamp_buy_pct: dec!(0.5),
            ..Self::generic_bps()
        }
    }

    /// Select the default cost model for `instrument`:
    /// - Crypto pairs (`BINANCE:*`, `COINBASE:*`, `*USDT`, `*-USD`, `BTC-EUR`) -> `crypto_bps(10)`
    /// - Indian equities/indices (`NSE:*`, `BSE:*`, `*.NS`, `*.BO`, `^NSEI`, `^BSESN`, ...) -> `in_delivery()`
    /// - US equities, ETFs and indices -> `us_zero()`
    /// - London (`LSE:*`, `LON:*`, `*.L`) -> `uk_shares()`
    /// - Everything else -> `generic_bps()`
    #[must_use]
    pub fn for_instrument(instrument: &InstrumentId) -> Self {
        if instrument.is_crypto_pair() {
            Self::crypto_bps(dec!(10))
        } else if instrument.is_indian_market() {
            Self::in_delivery()
        } else if instrument.is_us_listing() {
            Self::us_zero()
        } else if instrument.canonical().symbol().ends_with(".L") {
            Self::uk_shares()
        } else {
            Self::generic_bps()
        }
    }

    /// Cost model for one order: [`Self::for_instrument`], or the intraday preset when `intraday`
    /// is set. Returns `None` for `intraday` on an instrument that is not an Indian one.
    #[must_use]
    pub fn for_order(instrument: &InstrumentId, intraday: bool) -> Option<Self> {
        let default = Self::for_instrument(instrument);
        if !intraday {
            return Some(default);
        }
        (default == Self::in_delivery()).then(Self::in_intraday)
    }

    /// The model with the slippage that a market order for `qty` pays, its size included.
    #[must_use]
    pub fn for_size(&self, qty: Qty) -> Cow<'_, Self> {
        match &self.size {
            None => Cow::Borrowed(self),
            Some(size) => Cow::Owned(Self {
                slippage_bps: self.slippage_bps + size.impact_bps(qty),
                size: None,
                ..self.clone()
            }),
        }
    }

    /// Whether these are the charges of an Indian intraday trade.
    #[must_use]
    pub fn is_intraday(&self) -> bool {
        matches!(
            self.name.as_str(),
            "in-intraday" | "zerodha-intraday" | "groww-intraday"
        )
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
                least: None,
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
            Side::Sell => {
                let small = self.dp_small_sale.filter(|small| turnover < small.under);
                let dp = small.map_or(self.dp_per_sell, |small| small.dp);
                (pct(self.stt_sell_pct)?, Decimal::ZERO, dp)
            }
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
        self.fees_on(side, turnover, currency)
    }

    /// The fees of an order for `turnover`, rounded as in [`Self::compute_fees`].
    pub(crate) fn fees_on(
        &self,
        side: Side,
        turnover: Decimal,
        currency: Currency,
    ) -> Option<Money> {
        let scale = currency.minor_scale();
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
        most_payable(budget, price, step, |qty| {
            self.checked_fees(Side::Buy, price, qty, Decimal::ONE, currency)
        })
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
            self.for_size(qty).try_fill_price(side, price)?
        } else {
            price
        };
        let fill_price = fill.as_decimal();
        let turnover = fill_price.checked_mul(q)?;
        let slippage = fill_price
            .checked_sub(price.as_decimal())?
            .abs()
            .checked_mul(q)?;
        let size_cost = match self.size.as_ref().filter(|_| is_market) {
            None => None,
            Some(_) => {
                let small = self.try_fill_price(side, price)?;
                let added = fill_price.checked_sub(small.as_decimal())?.abs();
                Some(added.checked_mul(q)?.normalize())
            }
        };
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
            let Some(next) = exit_fees_at(close).and_then(price_covering) else {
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
            size_cost,
            charges: self.checked_charges(side, turnover)?,
            fees,
            exit_fees,
            breakeven_price,
            note: (side == Side::Buy)
                .then(|| self.assumption())
                .flatten()
                .map(Into::into),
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
    fn an_estimate_names_what_the_size_adds_to_a_market_order_only() {
        let bar = |close: Decimal| stockwise_types::Bar {
            instrument: "AAPL".parse().unwrap(),
            open_ts_ns: 0,
            close_ts_ns: 1,
            open: Price::try_new(dec!(100)).unwrap(),
            high: Price::try_new(close).unwrap(),
            low: Price::try_new(dec!(100)).unwrap(),
            close: Price::try_new(close).unwrap(),
            volume: dec!(10000),
        };
        // One day that moved 2%. 400 of 10,000 shares are 4%, and the root of that is 0.2.
        let model = CostModel {
            size: OrderSize::from_bars(&[bar(dec!(102))]),
            ..CostModel::us_zero()
        };
        let estimate = |model: &CostModel, market| {
            let (price, qty) = (Price::try_new(dec!(100)).unwrap(), Qty::new(dec!(400)));
            model
                .estimate_order(Side::Buy, price, qty, Currency::USD, market)
                .unwrap()
        };
        let sized = estimate(&model, true);
        assert_eq!(sized.fill_price, dec!(100.45));
        assert_eq!(
            (sized.slippage, sized.size_cost),
            (dec!(180), Some(dec!(160)))
        );
        let limit = estimate(&model, false);
        assert_eq!((limit.slippage, limit.size_cost), (dec!(0), None));
        let unknown = estimate(&CostModel::us_zero(), true);
        assert_eq!((unknown.slippage, unknown.size_cost), (dec!(20), None));
    }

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
            least: None,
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

    #[test]
    fn zerodha_charges_match_its_price_list() {
        let total = |symbol: &str, intraday, side| {
            CostModel::zerodha(&symbol.parse().unwrap(), intraday)
                .unwrap()
                .charges(side, dec!(100_000))
                .total()
        };
        // Per 100,000: STT 100, stamp 15, exchange 3.07 (BSE 3.75 until 2026), SEBI 0.10, GST 18% of the
        // last two and of brokerage, depository 15.34.
        assert_eq!(total("NSE:INFY", false, Side::Buy), dec!(118.7406));
        assert_eq!(total("NSE:INFY", false, Side::Sell), dec!(119.0806));
        assert_eq!(total("BSE:SBIN", false, Side::Buy), dec!(119.543));
        // Intraday: brokerage 20, STT 25 on the sell, stamp 3 on the buy.
        assert_eq!(total("NSE:INFY", true, Side::Buy), dec!(30.3406));
        assert_eq!(total("NSE:INFY", true, Side::Sell), dec!(52.3406));
        assert!(CostModel::zerodha(&"AAPL".parse().unwrap(), false).is_none());
    }

    /// Worked out by hand from Groww's price list, for one order of each value. STT is 0.1% each way, or
    /// 0.025% of an intraday sale; stamp duty is 0.015% or 0.003% of a buy; the exchange takes 0.00307%
    /// (BSE 0.00375% until 2026) and SEBI 0.0001%. GST is 18% of brokerage, exchange and SEBI, and inside `dp`.
    #[test]
    fn groww_charges_match_its_price_list() {
        let cost = |symbol: &str, intraday, side, value| {
            let model = CostModel::groww(&symbol.parse().unwrap(), intraday).unwrap();
            let c = model.charges(side, value);
            (c.brokerage, c.dp, c.total())
        };
        let (nse, delivery, day) = ("NSE:INFY", false, true);
        for (symbol, intraday, side, value, want) in [
            // The largest brokerage, from 20,000 on.
            (
                nse,
                delivery,
                Side::Buy,
                dec!(100000),
                (dec!(20), dec!(0), dec!(142.3406)),
            ),
            (
                nse,
                delivery,
                Side::Sell,
                dec!(100000),
                (dec!(20), dec!(23.60), dec!(150.9406)),
            ),
            (
                nse,
                delivery,
                Side::Buy,
                dec!(20000),
                (dec!(20), dec!(0), dec!(47.34812)),
            ),
            // In between it is 0.1%.
            (
                nse,
                delivery,
                Side::Buy,
                dec!(10000),
                (dec!(10), dec!(0), dec!(23.67406)),
            ),
            (
                nse,
                delivery,
                Side::Sell,
                dec!(10000),
                (dec!(10), dec!(23.60), dec!(45.77406)),
            ),
            // The smallest, up to 5,000.
            (
                nse,
                delivery,
                Side::Buy,
                dec!(5000),
                (dec!(5), dec!(0), dec!(11.83703)),
            ),
            (
                nse,
                delivery,
                Side::Buy,
                dec!(1000),
                (dec!(5), dec!(0), dec!(7.087406)),
            ),
            (
                nse,
                delivery,
                Side::Sell,
                dec!(1000),
                (dec!(5), dec!(23.60), dec!(30.537406)),
            ),
            // Under 200, 2.5% is less than 5. Under 100, Groww leaves out its part of the charge for a sale.
            (
                nse,
                delivery,
                Side::Sell,
                dec!(100),
                (dec!(2.5), dec!(23.60), dec!(26.6537406)),
            ),
            (
                nse,
                delivery,
                Side::Sell,
                dec!(80),
                (dec!(2), dec!(4.13), dec!(6.57299248)),
            ),
            (
                nse,
                day,
                Side::Buy,
                dec!(100000),
                (dec!(20), dec!(0), dec!(30.3406)),
            ),
            (
                nse,
                day,
                Side::Sell,
                dec!(100000),
                (dec!(20), dec!(0), dec!(52.3406)),
            ),
            (
                nse,
                day,
                Side::Buy,
                dec!(1000),
                (dec!(5), dec!(0), dec!(5.967406)),
            ),
            (
                "BSE:SBIN",
                delivery,
                Side::Buy,
                dec!(100000),
                (dec!(20), dec!(0), dec!(143.143)),
            ),
        ] {
            assert_eq!(
                cost(symbol, intraday, side, value),
                want,
                "{symbol} {intraday} {side:?} {value}"
            );
        }
        assert!(CostModel::groww(&"AAPL".parse().unwrap(), false).is_none());
    }

    #[test]
    fn a_cost_model_saved_by_an_older_version_is_read_and_looks_the_same() {
        let old = r#"{"name":"in-delivery","brokerage":{"flat":"20","percent":"0.1"},"stt_buy_pct":"0.1","stt_sell_pct":"0.1","exchange_pct":"0.00297","sebi_pct":"0.0001","stamp_buy_pct":"0.015","gst_pct":"18","dp_per_sell":"15.93","slippage_bps":"5"}"#;
        let model: CostModel = serde_json::from_str(old).unwrap();
        assert_eq!(model, CostModel::in_delivery());
        assert_eq!(serde_json::to_string(&model).unwrap(), old);
        let groww = CostModel::groww(&"INFY.NS".parse().unwrap(), false).unwrap();
        let saved = serde_json::to_string(&groww).unwrap();
        assert_eq!(serde_json::from_str::<CostModel>(&saved).unwrap(), groww);
    }

    #[test]
    fn for_order_offers_intraday_only_for_indian_instruments() {
        let name = |sym: &str, intraday| {
            CostModel::for_order(&sym.parse().unwrap(), intraday).map(|m| m.name)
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
        let model = |sym: &str| CostModel::for_instrument(&sym.parse().unwrap());
        for sym in ["SAP.DE", "HKEX:700", "TSX:RCI.B", "TSX:DLR.U", "GC=F"] {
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
        assert!(CostModel::for_order(&"SAP.DE".parse().unwrap(), true).is_none());
    }

    #[test]
    fn buying_in_london_pays_stamp_duty_and_says_what_it_assumes() {
        let model = |sym: &str| CostModel::for_instrument(&sym.parse().unwrap());
        for sym in ["VOD.L", "LON:VOD", "LSE:BP.", "VWRL.L"] {
            let uk = model(sym);
            assert_eq!(uk.name, "uk-shares", "{sym}");
            let buy = uk.charges(Side::Buy, dec!(1000));
            assert_eq!((buy.stamp, buy.brokerage), (dec!(5), dec!(2.5)), "{sym}");
            assert_eq!(uk.charges(Side::Sell, dec!(1000)).total(), dec!(2.5));
            assert_eq!(uk.slippage_bps, model("SAP.DE").slippage_bps);
        }
        for sym in ["^FTSE", "SAP.DE", "AAPL", "INFY.NS", "BTC-GBP"] {
            assert_ne!(model(sym).name, "uk-shares", "{sym}");
            assert_eq!(model(sym).assumption(), None, "{sym}");
        }

        let price = Price::try_new(dec!(10)).unwrap();
        let estimate = |side| {
            let qty = Qty::new(dec!(100));
            model("VOD.L").estimate_order(side, price, qty, Currency::GBP, false)
        };
        let buy = estimate(Side::Buy).unwrap();
        assert_eq!((buy.fees, buy.exit_fees), (dec!(7.50), dec!(2.50)));
        let note = buy.note.unwrap();
        for exempt in ["ETFs", "AIM"] {
            assert!(note.contains(exempt), "{note}");
        }
        assert_eq!(estimate(Side::Sell).unwrap().note, None);
    }

    /// BSE takes 300 rupees per crore from 1 January 2027, and 375 before. Worked out by hand for 100,000 rupees:
    /// 0.75 rupees less, and 18% GST on them.
    #[test]
    fn bse_takes_less_from_new_year_2027_in_india() {
        let ns = |time: &str| {
            let at = chrono::DateTime::parse_from_rfc3339(time).unwrap();
            at.timestamp_nanos_opt().unwrap()
        };
        let total = |list: PriceList, symbol: &str, intraday, side, time: &str| {
            let model = list.for_order(&symbol.parse().unwrap(), intraday).unwrap();
            model.at(ns(time)).charges(side, dec!(100_000)).total()
        };
        let last = "2026-12-31T23:59:59.999999999+05:30";
        let first = "2027-01-01T00:00:00+05:30";
        assert_eq!(ns(first) - ns(last), 1);
        for (list, side, intraday, before, after) in [
            (
                PriceList::Zerodha,
                Side::Buy,
                false,
                dec!(119.543),
                dec!(118.658),
            ),
            (
                PriceList::Zerodha,
                Side::Sell,
                false,
                dec!(119.883),
                dec!(118.998),
            ),
            (
                PriceList::Zerodha,
                Side::Buy,
                true,
                dec!(31.143),
                dec!(30.258),
            ),
            (
                PriceList::Groww,
                Side::Buy,
                false,
                dec!(143.143),
                dec!(142.258),
            ),
            (
                PriceList::Groww,
                Side::Sell,
                true,
                dec!(53.143),
                dec!(52.258),
            ),
        ] {
            for symbol in ["BSE:SBIN", "SBIN.BO", "500325.BO"] {
                let paid = |time| total(list, symbol, intraday, side, time);
                assert_eq!(paid("2026-12-31T10:00:00+05:30"), before, "{symbol}");
                assert_eq!(paid(last), before, "{symbol}");
                assert_eq!(paid(first), after, "{symbol}");
                assert_eq!(paid("2030-06-03T10:00:00+05:30"), after, "{symbol}");
            }
            let nse = |time| total(list, "INFY.NS", intraday, side, time);
            assert_eq!(nse(last), nse(first));
        }
        // The usual models know nothing of it.
        let usual = CostModel::for_instrument(&"SBIN.BO".parse().unwrap());
        assert_eq!(usual.at(ns(first)), usual);
        // What is saved with an order is settled, and reads as it always did.
        let model = CostModel::zerodha(&"SBIN.BO".parse().unwrap(), false).unwrap();
        for time in [last, first] {
            let settled = model.at(ns(time));
            assert_eq!(settled.at(ns(first)), settled);
            let saved = serde_json::to_string(&settled).unwrap();
            assert!(!saved.contains("exchange_change"), "{saved}");
        }
    }

    #[test]
    fn a_price_list_covers_its_own_market_and_leaves_the_rest_alone() {
        let id = |sym: &str| sym.parse::<InstrumentId>().unwrap();
        let zerodha = PriceList::Zerodha;
        for (sym, exchange_pct) in [
            ("NSE:INFY", dec!(0.00307)),
            ("INFY.NS", dec!(0.00307)),
            ("NSE_EQ:INFY", dec!(0.00307)),
            ("^NSEI", dec!(0.00307)),
            ("BSE:SBIN", dec!(0.00375)),
            ("500325.BO", dec!(0.00375)),
            ("^BSESN", dec!(0.00375)),
        ] {
            let model = zerodha.for_instrument(&id(sym));
            assert_eq!(model.name, "zerodha-delivery", "{sym}");
            assert_eq!(model.exchange_pct, exchange_pct, "{sym}");
            let bse = exchange_pct == dec!(0.00375);
            assert_eq!(model.exchange_change, bse.then_some(BSE_2027), "{sym}");
            let intraday = zerodha.for_order(&id(sym), true).unwrap();
            assert_eq!(intraday.name, "zerodha-intraday", "{sym}");
            assert!(intraday.is_intraday() && !model.is_intraday());
        }
        for sym in ["AAPL", "BINANCE:BTCUSDT", "VWRL.L", "SAP.DE"] {
            let usual = CostModel::for_instrument(&id(sym));
            assert_eq!(zerodha.for_instrument(&id(sym)), usual, "{sym}");
            assert!(zerodha.for_order(&id(sym), true).is_none(), "{sym}");
        }
        let groww = PriceList::Groww;
        for sym in ["INFY.NS", "BSE:SBIN"] {
            let (kept, day) = (id(sym), groww.for_order(&id(sym), true).unwrap());
            assert_eq!(groww.for_instrument(&kept).name, "groww-delivery");
            assert!(day.name == "groww-intraday" && day.is_intraday());
        }
        assert_eq!(groww.for_instrument(&id("AAPL")).name, "us-zero");
        for sym in ["INFY.NS", "BSE:SBIN", "AAPL"] {
            for intraday in [false, true] {
                assert_eq!(
                    PriceList::default().for_order(&id(sym), intraday),
                    CostModel::for_order(&id(sym), intraday),
                    "{sym}"
                );
            }
        }
    }
}
