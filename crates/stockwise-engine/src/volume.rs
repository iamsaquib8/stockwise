//! What the size of an order costs, and how much of it a bar lets through. Backtests, `run` and paper
//! orders all ask here.
//!
//! The price of a fill uses only bars that ended before it. The bar that fills an order limits the
//! quantity, because nobody can trade more than the market did, but never the price.

use crate::costs::CostModel;
use crate::error::EngineError;
use crate::price_limit::{LimitDay, one_price};
use crate::sim::{Charged, FillTiming, OpenOrder};
use crate::sizing::{parse_pct, round_down};
use rust_decimal::Decimal;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use stockwise_bus::hours;
use stockwise_types::{Bar, InstrumentId, Price, Qty, Side, SplitRatio};

/// Percent of a bar's volume that orders may take when nothing else is asked for.
pub const DEFAULT_MAX_VOLUME_PCT: Decimal = dec!(10);

/// Traded bars that the usual volume and the usual move are measured over.
pub(crate) const WINDOW: usize = 20;

/// The size of an order never costs more than this share of the price.
const MAX_IMPACT: f64 = 0.5;

/// How a backtest prices and limits fills by the volume of the bars.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "name", rename_all = "kebab-case")]
pub enum FillModel {
    /// Every order fills whole, at the fixed slippage of the cost model.
    Fixed,
    /// On top of the fixed slippage, a market or stop order pays the usual move of a bar times the
    /// square root of its share of the usual volume. All orders on a bar together get at most
    /// `max_volume_pct` percent of its volume.
    SquareRoot {
        /// Percent of a bar's volume.
        max_volume_pct: Decimal,
        /// Whether orders do not fill while an Indian share is locked at its price limit, see [`crate::price_limit`].
        #[serde(default)]
        price_limits: bool,
    },
}

impl Default for FillModel {
    fn default() -> Self {
        Self::SquareRoot {
            max_volume_pct: DEFAULT_MAX_VOLUME_PCT,
            price_limits: true,
        }
    }
}

impl FillModel {
    /// Name used in reports and by `--slippage`.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Fixed => "fixed",
            Self::SquareRoot { .. } => "square-root",
        }
    }

    /// Look at the price limits of Indian shares or not. [`Self::Fixed`] never does.
    #[must_use]
    pub const fn with_price_limits(self, on: bool) -> Self {
        match self {
            Self::Fixed => self,
            Self::SquareRoot { max_volume_pct, .. } => Self::SquareRoot {
                max_volume_pct,
                price_limits: on,
            },
        }
    }

    /// The model for the options as typed: a [`Self::name`] and a percentage such as `"10%"`.
    ///
    /// Fills at the close that gave the signal repeat an old result, so they are always
    /// [`Self::Fixed`].
    pub fn from_options(
        slippage: Option<&str>,
        max_volume: Option<&str>,
        timing: FillTiming,
    ) -> Result<Self, EngineError> {
        let invalid = |name, detail: &str| {
            Err(EngineError::InvalidParameter {
                name,
                detail: detail.into(),
            })
        };
        let fixed = match slippage {
            None => timing == FillTiming::SameClose,
            Some("fixed") => true,
            Some("square-root") if timing == FillTiming::SameClose => {
                return invalid("slippage", "fills at the close use fixed slippage only");
            }
            Some("square-root") => false,
            Some(_) => return invalid("slippage", "use \"square-root\" or \"fixed\""),
        };
        match max_volume {
            Some(_) if fixed => invalid(
                "max_volume",
                "fixed slippage has no volume limit; use square-root slippage and fills at the \
                 next open",
            ),
            None if fixed => Ok(Self::Fixed),
            None => Ok(Self::default()),
            Some(raw) => match parse_pct("max_volume", raw) {
                Ok(max_volume_pct) => Ok(Self::SquareRoot {
                    max_volume_pct,
                    price_limits: true,
                }),
                Err(detail) => invalid("max_volume", &detail),
            },
        }
    }
}

/// An order that wanted more than a bar let through.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CutOrder {
    /// Order id given by the strategy.
    pub client_order_id: String,
    /// Order id given by the simulated broker, as in its fills.
    pub venue_order_id: String,
    /// Instrument.
    pub instrument: InstrumentId,
    /// Buy or sell.
    pub side: Side,
    /// Quantity it wanted when it was first cut.
    pub qty: Qty,
    /// How much of that filled, on that bar or later.
    pub filled: Qty,
    /// Open of the bar that cut it first.
    pub price: Price,
}

/// An order that met a day on which its share was locked at its price limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockedOrder {
    /// Order id given by the strategy.
    pub client_order_id: String,
    /// Order id given by the simulated broker, as in its fills.
    pub venue_order_id: String,
    /// Instrument.
    pub instrument: InstrumentId,
    /// Buy at the upper limit, sell at the lower one.
    pub side: Side,
    /// The open of the first such day.
    pub since_ns: i64,
    /// How many such days it met.
    pub days: usize,
}

/// What the volume of the bars did to the orders of a backtest.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeEffects {
    /// Orders that wanted more than a bar let through.
    pub cut: Vec<CutOrder>,
    /// Market orders that had to wait because nothing traded on a bar.
    pub held_up: usize,
    /// Orders that did not fill on a day on which an Indian share was locked at its price limit.
    pub locked: Vec<LockedOrder>,
    /// Days on which an order filled although the share had one price, and it is not known whether that was a
    /// limit, because the day before may be missing.
    pub unsure_limits: usize,
    /// Instruments whose volume is not known. Their orders filled whole, at the fixed slippage.
    pub unknown: BTreeSet<InstrumentId>,
    /// Fills on bars that moved but came without volume. The usual volume took its place.
    pub estimated: usize,
    /// When each order that had to wait or was cut could first have filled, by its broker id.
    #[serde(skip)]
    pub(crate) due: BTreeMap<String, i64>,
}

impl VolumeEffects {
    /// Percent of the value of the cut orders that did not fill in the same order, or `None` when none
    /// was cut. A basket orders the rest again, so there the same shares can count more than once.
    #[must_use]
    pub fn unfilled_pct(&self) -> Option<Decimal> {
        let value = |qty: fn(&CutOrder) -> Decimal| {
            self.cut.iter().try_fold(Decimal::ZERO, |sum, c| {
                sum.checked_add(qty(c).checked_mul(c.price.as_decimal())?)
            })
        };
        let wanted = value(|c| c.qty.as_decimal())?;
        let filled = value(|c| c.filled.as_decimal())?;
        (wanted - filled)
            .checked_mul(Decimal::ONE_HUNDRED)?
            .checked_div(wanted)
    }
}

/// A finished bar with trading.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct TradedBar {
    volume: Decimal,
    /// The close before it, or its own open when there was none.
    before: Decimal,
    close: Decimal,
}

impl TradedBar {
    fn squared_move(&self) -> f64 {
        let price = |price: Decimal| price.to_f64().unwrap_or_default();
        (price(self.close) / price(self.before) - 1.0).powi(2)
    }
}

/// What the finished bars of one instrument say about its trading.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Traded {
    /// The last bars with trading.
    bars: VecDeque<TradedBar>,
    last_close: Option<Decimal>,
    /// Whether any bar ever had volume. Without one, a volume of zero means "not known".
    known: bool,
    /// The day of `last_close`, counted as in `hours::session_day`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_day: Option<i64>,
    /// The volume of the bar that began last is the usual one, because its own is missing.
    #[serde(skip)]
    estimated: bool,
}

impl Traded {
    fn mean(&self, of: impl Fn(&TradedBar) -> f64) -> Option<f64> {
        let sum: f64 = self.bars.iter().map(of).sum();
        (!self.bars.is_empty()).then_some(sum / self.bars.len() as f64)
    }

    fn usual_volume(&self) -> Option<f64> {
        self.mean(|bar| bar.volume.to_f64().unwrap_or_default())
    }

    fn usual_move(&self) -> Option<f64> {
        self.mean(TradedBar::squared_move).map(f64::sqrt)
    }

    /// See [`Volume::begin`].
    fn begin(&mut self, bar: &mut Bar, max_volume_pct: Decimal) -> bool {
        self.known |= bar.volume > Decimal::ZERO;
        self.estimated = false;
        let mut volume = bar.volume;
        if self.known && volume.is_zero() {
            // Without a trade the price cannot move either.
            if bar.high == bar.low {
                return false;
            }
            self.estimated = true;
            volume = self
                .usual_volume()
                .and_then(Decimal::from_f64)
                .unwrap_or_default();
        }
        bar.volume = allowed(&bar.instrument, volume, max_volume_pct);
        true
    }

    /// Learn from a bar that is over.
    fn end(&mut self, bar: &Bar) {
        // The first bar has no close before it, so its move counts from its open.
        let close = bar.close.as_decimal();
        let before = self.last_close.replace(close);
        self.last_day = Some(hours::session_day(&bar.instrument, bar.open_ts_ns));
        if bar.volume > Decimal::ZERO {
            self.known = true;
            self.bars.push_back(TradedBar {
                volume: bar.volume,
                before: before.unwrap_or(bar.open.as_decimal()),
                close,
            });
            if self.bars.len() > WINDOW {
                self.bars.pop_front();
            }
        }
    }

    /// The last close and its day.
    fn before(&self) -> Option<(Decimal, i64)> {
        self.last_close.zip(self.last_day)
    }

    /// What the size `qty` adds to the slippage, in basis points. `None` when nothing is known.
    fn impact_bps(&self, qty: Qty) -> Option<Decimal> {
        let (usual_volume, usual_move) = (self.usual_volume()?, self.usual_move()?);
        let share = qty.as_decimal().to_f64()? / usual_volume;
        let impact = (usual_move * share.sqrt()).min(MAX_IMPACT);
        Some(Decimal::from_f64(impact * 10_000.0)?.round_dp(4))
    }
}

/// What orders may take of `volume`, in whole shares.
fn allowed(instrument: &InstrumentId, volume: Decimal, max_volume_pct: Decimal) -> Decimal {
    round_down(instrument, volume / Decimal::ONE_HUNDRED * max_volume_pct)
}

/// Which volume limits an order of `run`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LimitedBy {
    /// That of the whole day, for a strategy on daily bars. Minutes add up to it.
    Day,
    /// That of the bar that fills it, whatever its length.
    Bar,
    /// That of a part of the session with so many minutes, for a strategy on such bars. Minutes add up to
    /// it.
    Part(u16),
    /// That of the whole week, for a strategy on weekly bars. Minutes and days add up to it.
    Week,
}

/// The price a market order got, before slippage, while the volume that limits it is still growing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Priced {
    pub(crate) price: Price,
    /// When that price was made.
    pub(crate) ts_ns: i64,
    /// When the order got it, which is the time of its fill. A quote can be older.
    pub(crate) got_ns: i64,
    /// See [`crate::NewPrice::opened_ns`].
    pub(crate) opened_ns: Option<i64>,
}

/// What the finished minutes of one day add up to so far. It belongs to the day and not to the price: an
/// order that is amended gets a new price, and the volume stays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Counted {
    /// Which day, as in [`OrderSize::take`].
    of: i64,
    volume: Decimal,
    /// The open of the last minute counted.
    last_ns: i64,
    /// The price of all of them, when they have only one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    one_price: Option<Price>,
}

/// What the size of a paper order costs, and for one of `run` also how much of it a bar lets through:
/// the rules of [`FillModel::SquareRoot`]. It is saved with the order, so that every program that
/// finds the order waiting fills it in the same way.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderSize {
    traded: Traded,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit: Option<Limit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) priced: Option<Priced>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    counted: Option<Counted>,
    /// What other orders took of the volume, and of which day or bar, see [`Self::take`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    taken: Option<(i64, Decimal)>,
    /// What the order was charged on the day of its last fill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) charged: Option<Charged>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Limit {
    max_volume_pct: Decimal,
    by: LimitedBy,
    /// See [`FillModel::SquareRoot`]. An order that an older version placed has none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    price_limits: bool,
}

impl OrderSize {
    /// The cost of size as `bars` tell it, which ended before the order is placed, oldest first. `None`
    /// when they have no volume: then size cannot be judged.
    #[must_use]
    pub fn from_bars<'a>(bars: impl IntoIterator<Item = &'a Bar>) -> Option<Self> {
        let mut size = Self::default();
        bars.into_iter().for_each(|bar| size.learn(bar));
        size.is_known().then_some(size)
    }

    /// Take in the next finished bar.
    pub fn learn(&mut self, bar: &Bar) {
        self.traded.end(bar);
    }

    /// Whether any bar had volume. If not, an order cannot be judged by its size.
    #[must_use]
    pub const fn is_known(&self) -> bool {
        self.traded.known
    }

    /// Limit the order too, as a backtest does by default.
    #[must_use]
    pub const fn limited(mut self, by: LimitedBy) -> Self {
        self.limit = Some(Limit {
            max_volume_pct: DEFAULT_MAX_VOLUME_PCT,
            by,
            price_limits: matches!(by, LimitedBy::Day),
        });
        self
    }

    fn waits_at_limits(&self) -> bool {
        self.limit.is_some_and(|limit| limit.price_limits)
    }

    /// Whether the share was locked at its price limit on the finished day `bar`.
    pub(crate) fn limit_day(&self, bar: &Bar) -> LimitDay {
        if self.waits_at_limits() {
            LimitDay::of(self.traded.before(), bar)
        } else {
            LimitDay::Free
        }
    }

    /// Whether the share can still turn out to be locked on the day `of`: all that was counted has one price, and
    /// that is at a limit. A backtest knows it from the finished day. Here the order waits until another
    /// price trades, or until the day is over.
    pub(crate) fn may_be_locked(&self, instrument: &InstrumentId, of: i64, side: Side) -> bool {
        let counted = self.counted.filter(|counted| counted.of == of);
        let price = counted.and_then(|counted| counted.one_price);
        self.waits_at_limits()
            && price.is_some_and(|price| {
                LimitDay::at(self.traded.before(), instrument, of, price).stops(side)
            })
    }

    pub(crate) fn limited_by(&self) -> Option<LimitedBy> {
        self.limit.map(|limit| limit.by)
    }

    /// What the size `qty` adds to the slippage, in basis points.
    #[must_use]
    pub fn impact_bps(&self, qty: Qty) -> Decimal {
        self.traded.impact_bps(qty).unwrap_or_default()
    }

    /// Begin the bar that decides what the order gets, see [`Volume::begin`].
    pub(crate) fn begin(&mut self, bar: &mut Bar) -> bool {
        self.limit
            .is_none_or(|limit| self.traded.begin(bar, limit.max_volume_pct))
    }

    /// Learn from that bar, for what is left of the order.
    pub(crate) fn end(&mut self, bar: &Bar) {
        self.traded.end(bar);
        (self.priced, self.counted, self.taken) = (None, None, None);
    }

    /// Note that another order got `qty` of the day or bar `of`. All orders together get no more than the
    /// limit.
    pub(crate) fn take(&mut self, of: i64, qty: Decimal) {
        let before = self.taken_of(of);
        self.taken = Some((of, before + qty));
    }

    /// What other orders got of the day or bar `of`.
    pub(crate) fn taken_of(&self, of: i64) -> Decimal {
        let taken = self.taken.filter(|(taken_of, _)| *taken_of == of);
        taken.map_or(Decimal::ZERO, |(_, qty)| qty)
    }

    /// Add a finished minute of the day `of`. One that was counted before does not count again.
    pub(crate) fn count(&mut self, of: i64, minute: &Bar) {
        let before = self.counted.filter(|counted| counted.of == of);
        let fresh = |counted: &Counted| minute.open_ts_ns > counted.last_ns;
        if before.as_ref().is_none_or(fresh) {
            let price = one_price(minute)
                .filter(|price| before.is_none_or(|counted| counted.one_price == Some(*price)));
            self.counted = Some(Counted {
                of,
                one_price: price,
                volume: before.map_or(Decimal::ZERO, |counted| counted.volume) + minute.volume,
                last_ns: minute.open_ts_ns,
            });
        }
    }

    /// What this order may still take of the volume of the day `of` that was counted so far.
    pub(crate) fn allowed_so_far(&self, instrument: &InstrumentId, of: i64) -> Decimal {
        let counted = self.counted.filter(|counted| counted.of == of);
        match (self.limit, counted) {
            (Some(limit), Some(counted)) => {
                allowed(instrument, counted.volume, limit.max_volume_pct) - self.taken_of(of)
            }
            _ => Decimal::ZERO,
        }
    }

    /// Count in new shares after a split. A price of an old share counts no more. `None` on overflow.
    pub(crate) fn after_split(&self, ratio: SplitRatio) -> Option<Self> {
        let mut new = self.clone();
        (new.priced, new.counted, new.taken) = (None, None, None);
        new.traded.last_close = match new.traded.last_close {
            Some(close) => Some(ratio.price(close)?),
            None => None,
        };
        for bar in &mut new.traded.bars {
            bar.volume = ratio.qty(bar.volume)?;
            bar.before = ratio.price(bar.before)?;
            bar.close = ratio.price(bar.close)?;
        }
        Some(new)
    }
}

/// [`FillModel::SquareRoot`] at work.
#[derive(Debug, Clone)]
pub(crate) struct Volume {
    max_volume_pct: Decimal,
    price_limits: bool,
    traded: BTreeMap<InstrumentId, Traded>,
    held_up: BTreeSet<String>,
    effects: VolumeEffects,
}

impl Volume {
    /// `None` for [`FillModel::Fixed`].
    pub(crate) fn new(model: FillModel) -> Option<Self> {
        let FillModel::SquareRoot {
            max_volume_pct,
            price_limits,
        } = model
        else {
            return None;
        };
        Some(Self {
            max_volume_pct,
            price_limits,
            traded: BTreeMap::new(),
            held_up: BTreeSet::new(),
            effects: VolumeEffects::default(),
        })
    }

    /// Begin a bar: put what orders may take of it in place of its volume. Returns whether anything
    /// trades on it.
    pub(crate) fn begin(&mut self, bar: &mut Bar) -> bool {
        let traded = self.traded.entry(bar.instrument.clone()).or_default();
        traded.begin(bar, self.max_volume_pct)
    }

    /// What a bar that begins says about the price limit of its share.
    pub(crate) fn limit_day(&self, bar: &Bar) -> LimitDay {
        if !self.price_limits {
            return LimitDay::Free;
        }
        let traded = self.traded.get(&bar.instrument);
        LimitDay::of(traded.and_then(Traded::before), bar)
    }

    /// Note an order that `bar` could have filled if its share had not been locked.
    pub(crate) fn note_locked(&mut self, order: &OpenOrder, venue_order_id: &str, ts_ns: i64) {
        self.note_due(venue_order_id, ts_ns);
        let mut locked = self.effects.locked.iter_mut().rev();
        if let Some(known) = locked.find(|l| l.venue_order_id == venue_order_id) {
            known.days += 1;
            return;
        }
        self.effects.locked.push(LockedOrder {
            client_order_id: order.client_order_id.clone(),
            venue_order_id: venue_order_id.to_string(),
            instrument: order.instrument.clone(),
            side: order.side,
            since_ns: ts_ns,
            days: 1,
        });
    }

    pub(crate) fn note_unsure_limit(&mut self) {
        self.effects.unsure_limits += 1;
    }

    /// Learn from a bar that is over.
    pub(crate) fn end(&mut self, bar: &Bar) {
        let traded = self.traded.entry(bar.instrument.clone()).or_default();
        traded.end(bar);
    }

    pub(crate) fn is_known(&self, instrument: &InstrumentId) -> bool {
        self.traded.get(instrument).is_some_and(|t| t.known)
    }

    /// `costs` with what the size `qty` adds to the slippage, judged by the bars that are over.
    pub(crate) fn costs(
        &self,
        instrument: &InstrumentId,
        qty: Qty,
        costs: &CostModel,
    ) -> CostModel {
        let traded = self.traded.get(instrument);
        let impact_bps = traded.and_then(|traded| traded.impact_bps(qty));
        CostModel {
            slippage_bps: costs.slippage_bps + impact_bps.unwrap_or_default(),
            ..costs.clone()
        }
    }

    /// Note a market order that finds nothing traded on the bar that opens at `ts_ns`.
    pub(crate) fn hold_up(&mut self, venue_order_id: &str, ts_ns: i64) {
        self.note_due(venue_order_id, ts_ns);
        self.held_up.insert(venue_order_id.to_string());
    }

    fn note_due(&mut self, venue_order_id: &str, ts_ns: i64) {
        let due = &mut self.effects.due;
        due.entry(venue_order_id.to_string()).or_insert(ts_ns);
    }

    /// Note an order that the bar opening at `ts_ns` reached but whose volume did not fill it whole.
    pub(crate) fn note_cut(&mut self, order: CutOrder, ts_ns: i64) {
        self.note_due(&order.venue_order_id, ts_ns);
        let seen = |c: &CutOrder| c.venue_order_id == order.venue_order_id;
        if !self.effects.cut.iter().rev().any(seen) {
            self.effects.cut.push(order);
        }
    }

    /// Note a fill of `qty`.
    pub(crate) fn note_fill(&mut self, venue_order_id: &str, instrument: &InstrumentId, qty: Qty) {
        match self.traded.get(instrument) {
            Some(traded) if traded.known => {
                self.effects.estimated += usize::from(traded.estimated);
            }
            _ => {
                self.effects.unknown.insert(instrument.clone());
            }
        }
        let mut cut = self.effects.cut.iter_mut().rev();
        if let Some(cut) = cut.find(|c| c.venue_order_id == venue_order_id) {
            cut.filled = Qty::new(cut.filled.as_decimal() + qty.as_decimal());
        }
    }

    pub(crate) fn effects(&self) -> VolumeEffects {
        VolumeEffects {
            held_up: self.held_up.len(),
            ..self.effects.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Orders wait in the account while the program is updated, so these texts must stay readable.
    #[test]
    fn the_limit_of_a_saved_order_keeps_its_name() {
        for (by, text) in [
            (LimitedBy::Day, r#""day""#),
            (LimitedBy::Bar, r#""bar""#),
            (LimitedBy::Part(60), r#"{"part":60}"#),
            (LimitedBy::Week, r#""week""#),
        ] {
            assert_eq!(serde_json::to_string(&by).unwrap(), text);
            assert_eq!(serde_json::from_str::<LimitedBy>(text).unwrap(), by);
            let size = OrderSize::default().limited(by);
            let saved = serde_json::to_value(&size).unwrap();
            assert_eq!(saved["limit"]["by"].to_string(), text);
            assert_eq!(serde_json::from_value::<OrderSize>(saved).unwrap(), size);
        }
    }

    fn bar(day: i64, close: Decimal, volume: Decimal) -> Bar {
        let close = Price::try_new(close).unwrap();
        Bar {
            instrument: "AAPL".parse().unwrap(),
            open_ts_ns: day,
            close_ts_ns: day,
            open: close,
            high: close,
            low: close,
            close,
            volume,
        }
    }

    fn volume(pct: Decimal) -> Volume {
        Volume::new(FillModel::SquareRoot {
            max_volume_pct: pct,
            price_limits: true,
        })
        .unwrap()
    }

    fn slippage(volume: &Volume, qty: Decimal) -> Decimal {
        let costs = CostModel::us_zero();
        volume
            .costs(&"AAPL".parse().unwrap(), Qty::new(qty), &costs)
            .slippage_bps
    }

    #[test]
    fn size_costs_the_usual_move_times_the_root_of_its_share() {
        let mut v = volume(dec!(10));
        // Nothing is known yet: the fixed 5 basis points.
        assert_eq!(slippage(&v, dec!(100)), dec!(5));
        // Moves of 0, +2% and -2%, volumes 5,000, 10,000 and 15,000.
        for (day, close, traded) in [(0, dec!(100), 5), (1, dec!(102), 10), (2, dec!(99.96), 15)] {
            v.end(&bar(day, close, Decimal::from(traded * 1_000)));
        }
        // 100 of the usual 10,000 is 1%, its root 0.1. The usual move is the root of (0 + 0.0004 +
        // 0.0004) / 3, so 1.63299%. That adds 16.3299 basis points.
        assert_eq!(slippage(&v, dec!(100)), dec!(21.3299));
        // Four times the size costs twice as much.
        assert_eq!(slippage(&v, dec!(400)), dec!(37.6599));
        // Never more than half of the price.
        assert_eq!(slippage(&v, dec!(100_000_000)), dec!(5005));
    }

    #[test]
    fn a_small_order_in_a_large_share_hardly_changes() {
        let mut v = volume(dec!(10));
        for day in 0..30 {
            let close = if day % 2 == 0 { dec!(100) } else { dec!(101.5) };
            v.end(&bar(day, close, dec!(50_000_000)));
        }
        let added = slippage(&v, dec!(100)) - dec!(5);
        assert!(added > dec!(0.2) && added < dec!(0.22), "{added}");
    }

    #[test]
    fn only_the_last_twenty_traded_bars_count() {
        let mut v = volume(dec!(10));
        v.end(&bar(0, dec!(1), dec!(1)));
        for day in 1..=21 {
            v.end(&bar(day, dec!(100), dec!(10_000)));
            // A day without trading says nothing about the usual volume.
            v.end(&bar(day, dec!(100), dec!(0)));
        }
        assert_eq!(slippage(&v, dec!(10_000)), dec!(5));
        assert_eq!(v.traded.values().next().unwrap().bars.len(), WINDOW);
    }

    #[test]
    fn a_bar_lets_a_whole_number_of_shares_through_or_nothing_or_all() {
        let mut v = volume(dec!(2.5));
        let mut begin = |traded| {
            let mut bar = bar(0, dec!(100), traded);
            (v.begin(&mut bar), bar.volume)
        };
        // Volume is not known yet, so the caller does not limit the order.
        assert_eq!(begin(dec!(0)), (true, dec!(0)));
        assert_eq!(begin(dec!(1_999)), (true, dec!(49)));
        assert_eq!(begin(dec!(39)), (true, dec!(0)));
        // From now on zero means that nothing traded, however long it lasts.
        for _ in 0..30 {
            assert_eq!(begin(dec!(0)), (false, dec!(0)));
        }
    }

    #[test]
    fn a_bar_that_moved_without_volume_takes_the_usual_one() {
        let mut v = volume(dec!(10));
        for (day, traded) in [(0, dec!(1_000)), (1, dec!(3_000))] {
            v.end(&bar(day, dec!(100), traded));
        }
        let mut moved = bar(2, dec!(100), dec!(0));
        moved.high = Price::try_new(dec!(101)).unwrap();
        assert!(v.begin(&mut moved));
        assert_eq!(moved.volume, dec!(200));
        let shares = Qty::new(dec!(200));
        v.note_fill("x", &moved.instrument, shares);
        assert!(v.begin(&mut bar(3, dec!(100), dec!(1_000))));
        v.note_fill("x", &moved.instrument, shares);
        assert_eq!(v.effects().estimated, 1);
        assert!(v.effects().unknown.is_empty());
    }

    #[test]
    fn options_name_one_model() {
        use FillTiming::{NextOpen, SameClose};
        let pct = |max_volume_pct| {
            Some(FillModel::SquareRoot {
                max_volume_pct,
                price_limits: true,
            })
        };
        for (slippage, max_volume, timing, want) in [
            (None, None, NextOpen, pct(dec!(10))),
            (Some("square-root"), None, NextOpen, pct(dec!(10))),
            (None, Some("2.5%"), NextOpen, pct(dec!(2.5))),
            (Some("fixed"), None, NextOpen, Some(FillModel::Fixed)),
            (None, None, SameClose, Some(FillModel::Fixed)),
            (Some("fixed"), None, SameClose, Some(FillModel::Fixed)),
            (Some("square-root"), None, SameClose, None),
            (Some("fixed"), Some("5%"), NextOpen, None),
            (None, Some("5%"), SameClose, None),
            (None, Some("5"), NextOpen, None),
            (None, Some("0%"), NextOpen, None),
            (None, Some("101%"), NextOpen, None),
            (Some("linear"), None, NextOpen, None),
        ] {
            let got = FillModel::from_options(slippage, max_volume, timing);
            assert_eq!(
                got.as_ref().ok(),
                want.as_ref(),
                "{slippage:?} {max_volume:?}"
            );
        }
        let json = serde_json::to_string(&FillModel::default()).unwrap();
        assert_eq!(
            json,
            r#"{"name":"square-root","max_volume_pct":"10","price_limits":true}"#
        );
        let read = |json: &str| serde_json::from_str::<FillModel>(json).unwrap();
        assert_eq!(read(&json), FillModel::default());
        // Results saved by older versions did not look at price limits.
        let old = r#"{"name":"square-root","max_volume_pct":"10"}"#;
        assert_eq!(read(old), FillModel::default().with_price_limits(false));
    }
}
