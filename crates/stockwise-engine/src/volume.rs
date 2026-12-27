//! What the size of an order costs in a backtest, and how much of it a bar lets through.
//!
//! The price of a fill uses only bars that ended before it. The bar that fills an order limits the
//! quantity, because nobody can trade more than the market did, but never the price.

use crate::costs::CostModel;
use crate::error::EngineError;
use crate::sim::FillTiming;
use crate::sizing::{parse_pct, round_down};
use rust_decimal::Decimal;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use stockwise_types::{Bar, InstrumentId, Price, Qty, Side};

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
    },
}

impl Default for FillModel {
    fn default() -> Self {
        Self::SquareRoot {
            max_volume_pct: DEFAULT_MAX_VOLUME_PCT,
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
                Ok(max_volume_pct) => Ok(Self::SquareRoot { max_volume_pct }),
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

/// What the volume of the bars did to the orders of a backtest.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeEffects {
    /// Orders that wanted more than a bar let through.
    pub cut: Vec<CutOrder>,
    /// Market orders that had to wait because nothing traded on a bar.
    pub held_up: usize,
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

/// What the finished bars of one instrument say about its trading.
#[derive(Debug, Clone, Default)]
struct Traded {
    /// Volume and squared move of the last traded bars.
    bars: VecDeque<(f64, f64)>,
    last_close: Option<f64>,
    /// Whether any bar ever had volume. Without one, a volume of zero means "not known".
    known: bool,
    /// The volume of the bar that began last is the usual one, because its own is missing.
    estimated: bool,
}

impl Traded {
    fn usual_volume(&self) -> Option<f64> {
        let sum: f64 = self.bars.iter().map(|(volume, _)| volume).sum();
        (!self.bars.is_empty()).then_some(sum / self.bars.len() as f64)
    }

    fn usual_move(&self) -> Option<f64> {
        let sum: f64 = self.bars.iter().map(|(_, squared)| squared).sum();
        (!self.bars.is_empty()).then(|| (sum / self.bars.len() as f64).sqrt())
    }
}

/// [`FillModel::SquareRoot`] at work.
#[derive(Debug, Clone)]
pub(crate) struct Volume {
    max_volume_pct: Decimal,
    traded: BTreeMap<InstrumentId, Traded>,
    held_up: BTreeSet<String>,
    effects: VolumeEffects,
}

impl Volume {
    /// `None` for [`FillModel::Fixed`].
    pub(crate) fn new(model: FillModel) -> Option<Self> {
        let FillModel::SquareRoot { max_volume_pct } = model else {
            return None;
        };
        Some(Self {
            max_volume_pct,
            traded: BTreeMap::new(),
            held_up: BTreeSet::new(),
            effects: VolumeEffects::default(),
        })
    }

    /// Begin a bar: put what orders may take of it in place of its volume. Returns whether anything
    /// trades on it.
    pub(crate) fn begin(&mut self, bar: &mut Bar) -> bool {
        let traded = self.traded.entry(bar.instrument.clone()).or_default();
        traded.known |= bar.volume > Decimal::ZERO;
        traded.estimated = false;
        let mut volume = bar.volume;
        if traded.known && volume.is_zero() {
            // Without a trade the price cannot move either.
            if bar.high == bar.low {
                return false;
            }
            traded.estimated = true;
            volume = traded
                .usual_volume()
                .and_then(Decimal::from_f64)
                .unwrap_or_default();
        }
        let share = volume / Decimal::ONE_HUNDRED * self.max_volume_pct;
        bar.volume = round_down(&bar.instrument, share);
        true
    }

    /// Learn from a bar that is over.
    pub(crate) fn end(&mut self, bar: &Bar) {
        let traded = self.traded.entry(bar.instrument.clone()).or_default();
        let (Some(open), Some(close)) = (
            bar.open.as_decimal().to_f64(),
            bar.close.as_decimal().to_f64(),
        ) else {
            return;
        };
        // The first bar has no close before it, so its move counts from its open.
        let before = traded.last_close.replace(close).unwrap_or(open);
        let volume = bar.volume.to_f64().filter(|v| *v > 0.0);
        if let Some(volume) = volume {
            traded.known = true;
            traded
                .bars
                .push_back((volume, (close / before - 1.0).powi(2)));
            if traded.bars.len() > WINDOW {
                traded.bars.pop_front();
            }
        }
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
        let impact_bps = || {
            let traded = self.traded.get(instrument)?;
            let (usual_volume, usual_move) = (traded.usual_volume()?, traded.usual_move()?);
            let share = qty.as_decimal().to_f64()? / usual_volume;
            let impact = (usual_move * share.sqrt()).min(MAX_IMPACT);
            Some(Decimal::from_f64(impact * 10_000.0)?.round_dp(4))
        };
        CostModel {
            slippage_bps: costs.slippage_bps + impact_bps().unwrap_or_default(),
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
        let pct = |max_volume_pct| Some(FillModel::SquareRoot { max_volume_pct });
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
        assert_eq!(json, r#"{"name":"square-root","max_volume_pct":"10"}"#);
        assert_eq!(
            serde_json::from_str::<FillModel>(&json).unwrap(),
            FillModel::default()
        );
    }
}
