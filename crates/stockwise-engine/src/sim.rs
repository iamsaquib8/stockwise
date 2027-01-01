//! `SimBroker`: takes an order from acceptance through the risk checks and matching to the ledger.
//!
//! Backtests own one. Paper trading loads one from its database for each operation, so both
//! accept, refuse, fill and expire orders by the same rules.

use crate::calendar::{is_long, week_start};
use crate::costs::{CostModel, PriceList, most_payable};
use crate::dividends::{self, DividendBook, DividendPayment, pay};
use crate::error::{EngineError, RiskRejectReason};
use crate::fill::{
    Match, first_price_ts_ns, is_one_shot, match_now, match_waiting, price_quote, tick_price,
};
use crate::ledger::PortfolioLedger;
use crate::loss_limit::{LOST_TOO_MUCH, LossLimit};
use crate::price_limit::LimitDay;
use crate::risk_gate::{
    RiskGate, effective_amend_order_type, expected_price, is_strictly_reducing, only_reduces,
};
use crate::session::Broker;
use crate::short::{FORCED_ID, ForcedCover, MAINTENANCE_PCT, ShortSummary, ShortTerms};
use crate::sizing::quantity_step;
use crate::today::{
    BAR_END_SLACK_NS, NS_PER_UTC_DAY, PriceDate, TradingDay, event_day, next_session_day,
    order_day, session_day, utc_day_index,
};
use crate::volume::{CutOrder, FillModel, LimitedBy, OrderSize, Priced, Volume, VolumeEffects};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use stockwise_bus::hours::Hours;
use stockwise_types::{
    Bar, Currency, Dividend, ExecutionEvent, Fill, InstrumentId, MarketEvent, Money, OrderIntent,
    OrderType, Position, Price, Qty, RiskLimits, SessionState, Side, TimeInForce,
};

/// No stock market stays closed for longer, holidays included.
const LONGEST_CLOSURE_DAYS: i64 = 10;

const MINUTE_NS: i64 = 60 * 1_000_000_000;

/// When an order decided on a finished bar fills. Orders decided on a quote fill on that quote.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FillTiming {
    /// Market, `Ioc` and `Fok` orders fill at the close that produced the signal, a price that
    /// could no longer be traded. Limits and stops wait for the next event. Kept to show what the
    /// old fill price did. Cash, warm-up and drawdown follow today's rules.
    SameClose,
    /// Every order waits for the next price: the next bar's open, or the next quote.
    #[default]
    NextOpen,
}

/// An accepted order that has not finished.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenOrder {
    /// Client order identifier.
    pub client_order_id: String,
    /// Instrument to trade.
    pub instrument: InstrumentId,
    /// Buy or sell.
    pub side: Side,
    /// Quantity still open.
    pub qty: Qty,
    /// Order type. A stop-limit that has triggered is shown as a limit.
    pub order_type: OrderType,
    /// Time in force.
    pub tif: TimeInForce,
    /// When it was placed, in UTC nanoseconds.
    pub placed_ns: i64,
    /// Set for a market order of `run`, which gets only a part of the volume, as in a backtest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by_volume: Option<ByVolume>,
}

/// How far a market order of `run` is that gets only a part of the volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByVolume {
    /// Which volume counts.
    pub limited_by: LimitedBy,
    /// The price it got before slippage, and when. It is booked once enough was traded, or when that day or
    /// bar is over. `None` while it has no price.
    pub priced: Option<(Price, i64)>,
}

/// An [`OpenOrder`] with what is needed to fill it later.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WaitingOrder {
    pub(crate) order: OpenOrder,
    pub(crate) venue_order_id: String,
    pub(crate) currency: Currency,
    pub(crate) cost_model: CostModel,
    /// Only a price from this time on may fill it: when it was placed or last amended, or when the stop of a
    /// stop-limit was reached.
    pub(crate) eligible_ns: i64,
    /// [`session_day`] of the first price that could have filled it. A `Day` order ends with it.
    pub(crate) first_day: Option<i64>,
    /// Whether the order size and position limits were applied when it was accepted. They are not
    /// for an order that only reduces a position, so if it no longer does, its fill is checked. The
    /// same goes for an order placed before its instrument had a price to measure it at.
    pub(crate) limits_checked: bool,
    /// It was no larger than the holding when it was accepted, or was sent where short selling is
    /// off. If the holding has shrunk by the time it fills, it closes what is left and no more.
    pub(crate) closes_only: bool,
    /// What it traded and paid on the day of its last fill. Saved with a paper order that the volume
    /// limits. No other is split, but for the books of coins, which have no flat charges.
    pub(crate) charged: Option<Charged>,
}

/// What an order traded and paid on one day. A broker charges an order once a day, however many trades
/// it takes, so the smallest and largest brokerage and the charge for a sale count for all of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Charged {
    /// [`session_day`] of the fills.
    day: i64,
    turnover: Decimal,
    fees: Decimal,
}

impl WaitingOrder {
    fn is_one_shot(&self) -> bool {
        is_one_shot(self.order.order_type, self.order.tif)
    }

    /// Which volume limits this paper order. Limits and stops of `run`, which no built-in strategy
    /// sends, fill whole.
    fn limited_by(&self) -> Option<LimitedBy> {
        let size = self.cost_model.size.as_ref()?;
        size.limited_by()
            .filter(|_| self.order.order_type == OrderType::Market)
    }

    fn priced(&self) -> Option<&Priced> {
        self.cost_model.size.as_ref()?.priced.as_ref()
    }

    /// The order for others to read.
    pub(crate) fn shown(&self) -> OpenOrder {
        OpenOrder {
            by_volume: self.limited_by().map(|limited_by| ByVolume {
                limited_by,
                priced: self.priced().map(|priced| (priced.price, priced.got_ns)),
            }),
            ..self.order.clone()
        }
    }

    /// What a fill now adds to the charges of the day, and what they are with it.
    fn fee(&self, price: Price, qty: Qty, at_ns: i64) -> Option<(Money, Charged)> {
        let day = session_day(&self.order.instrument, at_ns);
        let before = self.charged.filter(|charged| charged.day == day);
        let (turnover, paid) = before.map_or_else(Default::default, |c| (c.turnover, c.fees));
        let turnover = price
            .as_decimal()
            .checked_mul(qty.as_decimal().abs())?
            .checked_add(turnover)?;
        let all = self
            .cost_model
            .fees_on(self.order.side, turnover, self.currency)?;
        let fee = Money::new(all.amount.checked_sub(paid)?, self.currency);
        let fees = all.amount;
        Some((
            fee,
            Charged {
                day,
                turnover,
                fees,
            },
        ))
    }
}

/// A price for the waiting orders, see [`crate::PaperBackplane::on_prices`].
#[derive(Debug, Clone, PartialEq)]
pub struct NewPrice {
    /// The quote or bar.
    pub event: MarketEvent,
    /// When the bar this quote falls in opened. A backtest fills market orders at that open, where money
    /// from a sale at the same open does not count yet. So it does not here, also when the quote comes
    /// later. `None` counts all money there is before the quote, or before the open of a bar.
    pub opened_ns: Option<i64>,
    /// For a finished bar that is longer than a minute: the orders whose limit is the volume of just this
    /// bar. Its length does not tell, because a week can have one trading day, and a day one hour.
    pub whole: Option<LimitedBy>,
}

impl From<MarketEvent> for NewPrice {
    fn from(event: MarketEvent) -> Self {
        Self {
            event,
            opened_ns: None,
            whole: None,
        }
    }
}

impl From<Bar> for NewPrice {
    fn from(bar: Bar) -> Self {
        MarketEvent::Bar(bar).into()
    }
}

impl NewPrice {
    /// The finished `bar` of a strategy whose orders are limited `by` its volume.
    #[must_use]
    pub fn whole(bar: Bar, by: LimitedBy) -> Self {
        Self {
            whole: Some(by),
            ..bar.into()
        }
    }
}

/// An event on its way through the broker, and what it did to the orders.
#[derive(Debug, Clone)]
struct Shown {
    event: MarketEvent,
    /// `event` less the book levels already taken. With a volume limit, the volume of a bar is what
    /// orders may still take of it.
    seen: MarketEvent,
    now_ns: i64,
    /// See [`NewPrice::opened_ns`].
    opened_ns: Option<i64>,
    /// See [`NewPrice::whole`].
    whole: Option<LimitedBy>,
    /// False for a bar on which nothing traded: it reaches no order.
    traded: bool,
    /// Whether the share is locked at its price limit on it.
    limit: LimitDay,
    executions: Vec<ExecutionEvent>,
}

impl Shown {
    fn new(event: MarketEvent, now_ns: i64) -> Self {
        Self {
            seen: event.clone(),
            event,
            now_ns,
            opened_ns: None,
            whole: None,
            traded: true,
            limit: LimitDay::Free,
            executions: Vec::new(),
        }
    }
}

/// What orders that the volume limits and that were placed earlier may still do. A backtest fills all orders of
/// an open at once, in the order they were placed.
#[derive(Debug, Clone, Default)]
struct Ahead {
    /// Cash that those with a price can still need.
    reserved: Decimal,
    /// One of them trades the same share.
    same_share: bool,
}

/// The rules for selling short at work.
#[derive(Debug, Clone)]
struct Short {
    terms: ShortTerms,
    payments: Vec<DividendPayment>,
    covers: Vec<ForcedCover>,
    /// [`session_day`] of the last event of each instrument.
    days: BTreeMap<InstrumentId, i64>,
}

impl Short {
    /// Pay for the nights of `instrument` until `day` that were not paid yet, at `price`.
    fn charge(
        &mut self,
        ledger: &mut PortfolioLedger,
        instrument: &InstrumentId,
        price: Price,
        day: i64,
        ts_ns: i64,
    ) -> Result<(), EngineError> {
        let last = self.days.entry(instrument.clone()).or_insert(day);
        let nights = day - std::mem::replace(last, day.max(*last));
        if nights > 0 {
            let amount = self.terms.cost(price.as_decimal(), nights);
            let cost = Dividend {
                instrument: instrument.clone(),
                ex_ns: ts_ns,
                amount: amount.ok_or(EngineError::Overflow("cost of borrowed shares"))?,
            };
            self.payments.extend(pay(ledger, &cost, ts_ns)?);
        }
        Ok(())
    }
}

/// Whether `shown` is a bar of several days of `instrument`.
fn is_long_of(shown: &Shown, instrument: &InstrumentId) -> bool {
    matches!(&shown.event, MarketEvent::Bar(bar) if is_long(bar) && bar.instrument == *instrument)
}

fn is_forced(waiting: &WaitingOrder) -> bool {
    // Not by the client's id, which a strategy chooses.
    waiting.venue_order_id.starts_with(FORCED_ID)
}

/// Why a fill may not add to a position.
enum Blocked {
    NoShorts,
    /// The order was meant to close a position that is gone or smaller now.
    ClosesOnly,
    /// A holding has no price, so the daily loss is unknown.
    NoPrice,
    /// Kill switch or daily loss limit.
    Halted(RiskRejectReason),
    Limit(RiskRejectReason),
    NoCash,
    NoSecurity,
}

impl Blocked {
    /// The account does not pay for an order of this side.
    const fn unpaid(side: Side) -> Self {
        match side {
            Side::Buy => Self::NoCash,
            Side::Sell => Self::NoSecurity,
        }
    }
}

/// The rule behind an order that the free cash does not pay for.
pub(crate) const NO_CASH: &str = "not enough cash";

/// The rule behind a short sale that the account is not worth enough for.
pub(crate) const NO_SECURITY: &str = "not enough security for a short sale";

/// The rule behind a purchase of a strategy that sells short.
const ONLY_COVERS: &str = "this strategy sells short, so it only buys what it owes";

/// Currency and costs of an order, looked up by the order's own instrument.
#[derive(Debug, Clone)]
pub enum OrderTerms {
    /// One currency, and the charges of [`CostModel::of`], as in a backtest.
    Fixed {
        /// Settlement currency.
        currency: Currency,
        /// Fees and slippage.
        cost_model: Box<CostModel>,
    },
    /// The instrument's own currency and default cost model.
    PerInstrument {
        /// Currency of instruments whose own currency is not known.
        fallback: Currency,
    },
    /// The instrument's own currency, and the price list that counted when the order was placed.
    Dated {
        /// Currency of instruments whose own currency is not known.
        fallback: Currency,
        /// Each price list with the time it counts from, the oldest first. The first one also counts
        /// before its time.
        charges: Vec<(i64, PriceList)>,
    },
}

impl OrderTerms {
    fn of(&self, instrument: &InstrumentId, now_ns: i64) -> (Currency, CostModel) {
        let (currency, cost_model) = match self {
            Self::Fixed {
                currency,
                cost_model,
            } => (*currency, cost_model.of(instrument)),
            Self::PerInstrument { fallback } => (
                instrument.infer_currency(*fallback),
                CostModel::for_instrument(instrument),
            ),
            Self::Dated { fallback, charges } => {
                let begun = charges.iter().rfind(|(from_ns, _)| *from_ns <= now_ns);
                let list = begun.or(charges.first()).map(|(_, list)| *list);
                (
                    instrument.infer_currency(*fallback),
                    list.unwrap_or_default().for_instrument(instrument),
                )
            }
        };
        (currency, cost_model.at(now_ns))
    }
}

/// Simulated broker shared by backtests and paper trading.
#[derive(Debug, Clone)]
pub struct SimBroker {
    pub(crate) ledger: PortfolioLedger,
    pub(crate) last_prices: BTreeMap<InstrumentId, Price>,
    /// Holdings that have no price only until it is known whether they were split.
    pub(crate) in_doubt: BTreeSet<InstrumentId>,
    /// In the order they were placed, which is the order they fill in.
    pub(crate) waiting: Vec<WaitingOrder>,
    /// The event orders are being decided on, less the book levels already taken.
    pub(crate) current: Option<MarketEvent>,
    pub(crate) venue_prefix: &'static str,
    pub(crate) venue_seq: u64,
    gate: RiskGate,
    terms: OrderTerms,
    timing: FillTiming,
    allow_short: bool,
    pub(crate) today: TradingDay,
    rejections: BTreeMap<String, usize>,
    dividends: DividendBook,
    dividend_payments: Vec<DividendPayment>,
    /// Bars given to [`Self::begin_bars`] whose close has not come yet.
    begun: Vec<Shown>,
    /// Instruments whose begun bar has closed, but which [`Broker::on_market`] has not been given.
    closed: Vec<InstrumentId>,
    /// What the bars in `closed` did to the orders.
    untold: Vec<ExecutionEvent>,
    /// Limits and prices fills on bars by volume. `None` fills every order whole, but for the paper orders
    /// that have a limit of their own.
    volume: Option<Volume>,
    /// The orders placed before the one being filled.
    ahead: Ahead,
    /// Set for a backtest of a strategy that sells short, see [`crate::ShortTerms`].
    short: Option<Short>,
    /// What the volume did to paper orders, for the user.
    pub(crate) notes: Vec<String>,
    /// The limit that ended the purchases of the strategy.
    stopped: Option<LossLimit>,
    /// Shown to a basket after that: without money it decides nothing, and its shares stay.
    no_money: PortfolioLedger,
}

impl SimBroker {
    /// Broker over `ledger` with no orders. Fails when `limits` are not valid.
    pub fn new(
        ledger: PortfolioLedger,
        limits: RiskLimits,
        terms: OrderTerms,
        timing: FillTiming,
        allow_short: bool,
    ) -> Result<Self, EngineError> {
        limits.validate()?;
        Ok(Self {
            ledger,
            last_prices: BTreeMap::new(),
            in_doubt: BTreeSet::new(),
            waiting: Vec::new(),
            current: None,
            venue_prefix: "sim",
            venue_seq: 0,
            gate: RiskGate::new(limits),
            terms,
            timing,
            allow_short,
            today: TradingDay {
                complete: true,
                ..TradingDay::default()
            },
            rejections: BTreeMap::new(),
            dividends: DividendBook::default(),
            dividend_payments: Vec::new(),
            begun: Vec::new(),
            closed: Vec::new(),
            untold: Vec::new(),
            volume: None,
            ahead: Ahead::default(),
            short: None,
            notes: Vec::new(),
            stopped: None,
            no_money: PortfolioLedger::new(),
        })
    }

    /// Price and limit fills on bars by `model`. `earlier` bars tell what is usual at the start.
    #[must_use]
    pub fn with_fill_model(mut self, model: FillModel, earlier: &[MarketEvent]) -> Self {
        self.volume = Volume::new(model);
        if let Some(volume) = &mut self.volume {
            for event in earlier {
                if let MarketEvent::Bar(bar) = event {
                    volume.end(bar);
                }
            }
        }
        self
    }

    /// What the volume of the bars did to the orders so far.
    #[must_use]
    pub fn volume_effects(&self) -> VolumeEffects {
        self.volume
            .as_ref()
            .map(Volume::effects)
            .unwrap_or_default()
    }

    /// Pay `dividends` on their ex-dates to the positions held then. Only [`Broker::on_market`]
    /// pays them, which is what a backtest calls.
    #[must_use]
    pub fn with_dividends(mut self, dividends: &[Dividend]) -> Self {
        self.dividends = DividendBook::new(dividends);
        self
    }

    /// Let a strategy sell short on these terms. A purchase then only ever closes a position, as a sale
    /// does without them. Only [`Broker::on_market`], which a backtest calls, charges for the borrowed shares
    /// and buys them back when the account no longer covers the loss.
    #[must_use]
    pub fn with_short_terms(mut self, terms: ShortTerms) -> Self {
        self.allow_short = true;
        self.short = Some(Short {
            terms,
            payments: Vec::new(),
            covers: Vec::new(),
            days: BTreeMap::new(),
        });
        self
    }

    /// What selling short did so far, `None` without [`Self::with_short_terms`].
    pub fn short_summary(&self) -> Result<Option<ShortSummary>, EngineError> {
        let Some(short) = &self.short else {
            return Ok(None);
        };
        Ok(Some(ShortSummary {
            borrow_rate_pct: short.terms.borrow_rate_pct,
            borrow_cost: -dividends::total(&short.payments)?,
            forced_covers: short.covers.clone(),
            ends_uncovered: self.uncovered().is_some() && !self.waiting.iter().any(is_forced),
            payments: short.payments.clone(),
        }))
    }

    /// Pay for the shares of `event` that were owed since its last session, at the close before.
    fn pay_for_borrowing(&mut self, event: &MarketEvent) -> Result<(), EngineError> {
        let Some(short) = &mut self.short else {
            return Ok(());
        };
        let ts_ns = first_price_ts_ns(event);
        // Also for shares without a bar that day: the lender wants the money all the same.
        let owes = |p: &&Position| p.net_qty() < Decimal::ZERO;
        let owed = self.ledger.positions.values().filter(owes);
        // A bar of several days that has begun pays for its nights at its own close, see [`Self::pay_within`].
        let begun = |p: &&Position| self.begun.iter().any(|s| is_long_of(s, &p.instrument));
        let owed = owed.filter(|p| !begun(p));
        let owed: BTreeSet<_> = owed.map(|p| p.instrument.clone()).collect();
        for instrument in owed {
            let day = session_day(&instrument, ts_ns);
            if let Some(price) = self.last_prices.get(&instrument) {
                short.charge(&mut self.ledger, &instrument, *price, day, ts_ns)?;
            }
        }
        // A position that opens now is owed from this day on.
        let own = event.instrument();
        short.days.insert(own.clone(), session_day(own, ts_ns));
        Ok(())
    }

    /// At the close of `event`, a bar of several days: pay for the nights until then of the shares owed that have
    /// no bar now. Their prices can have ended, and then nothing else would charge for the last week.
    fn pay_for_quiet(&mut self, event: &MarketEvent) -> Result<(), EngineError> {
        let (Some(short), MarketEvent::Bar(bar)) = (&mut self.short, event) else {
            return Ok(());
        };
        if !is_long(bar) {
            return Ok(());
        }
        let begun = |p: &Position| {
            self.begun
                .iter()
                .any(|s| *s.event.instrument() == p.instrument)
        };
        let owed = self.ledger.positions.values();
        let quiet = owed.filter(|p| p.net_qty() < Decimal::ZERO && !begun(p));
        let quiet: BTreeSet<_> = quiet.map(|p| p.instrument.clone()).collect();
        for instrument in quiet {
            let day = session_day(&instrument, bar.close_ts_ns);
            if let Some(price) = self.last_prices.get(&instrument) {
                short.charge(&mut self.ledger, &instrument, *price, day, bar.close_ts_ns)?;
            }
        }
        Ok(())
    }

    /// Pay what falls due inside `event`, a bar of several days: dividends, and the nights between its open and
    /// its close for the shares owed since that open. They cost what they are worth at its close, which the
    /// account is valued at then too.
    fn pay_within(&mut self, event: &MarketEvent) -> Result<(), EngineError> {
        self.pay_dividends_within(event)?;
        let (Some(short), MarketEvent::Bar(bar)) = (&mut self.short, event) else {
            return Ok(());
        };
        let own = self.ledger.position(&bar.instrument);
        if !is_long(bar) || own.is_none_or(|p| p.net_qty() >= Decimal::ZERO) {
            return Ok(());
        }
        let day = session_day(&bar.instrument, bar.close_ts_ns);
        short.charge(
            &mut self.ledger,
            &bar.instrument,
            bar.close,
            day,
            bar.close_ts_ns,
        )?;
        Ok(())
    }

    /// What the account and the shares it owes are worth, when it no longer covers the loss of a rise.
    fn uncovered(&self) -> Option<(Decimal, Decimal)> {
        self.short.as_ref()?;
        let mut positions = self.ledger.positions.values();
        let currency = positions.find(|p| p.net_qty() < Decimal::ZERO)?.currency;
        let equity = self.ledger.equity(currency, &self.last_prices).ok()?;
        let owed = self.ledger.owed(currency, &self.last_prices)?;
        let least = owed.checked_mul(MAINTENANCE_PCT / Decimal::ONE_HUNDRED);
        least
            .is_none_or(|least| equity < least)
            .then_some((equity, owed))
    }

    /// Before the first price of a new moment: buy everything back at that open when the account was worth
    /// too little for the shares it owes at the last close. While another share still trades there is no
    /// close to judge the account by.
    fn cover_when_due(&mut self, event: &MarketEvent, out: &mut Vec<ExecutionEvent>) {
        if !self.begun.is_empty() {
            return;
        }
        let now_ns = first_price_ts_ns(event);
        let Some((equity, owed_value)) = self.uncovered() else {
            return;
        };
        let Some(short) = &mut self.short else {
            return;
        };
        let owes = |p: &&Position| p.net_qty() < Decimal::ZERO;
        let owed: Vec<_> = self.ledger.positions.values().filter(owes).collect();
        // The strategy may be buying all of it back by itself.
        let covers = |w: &WaitingOrder| {
            let mut own = owed.iter().filter(|p| p.instrument == w.order.instrument);
            is_forced(w)
                || (w.order.side == Side::Buy
                    && w.order.order_type == OrderType::Market
                    // One that needs the whole volume can end without a share.
                    && w.order.tif != TimeInForce::Fok
                    && own.any(|p| w.order.qty.as_decimal() >= p.net_qty().abs()))
        };
        let covered: BTreeSet<_> = (self.waiting.iter().filter(|w| covers(w)))
            .map(|w| w.order.instrument.clone())
            .collect();
        let forced: Vec<_> = owed
            .into_iter()
            .filter(|p| !covered.contains(&p.instrument))
            .collect();
        // What it wanted with these shares ends. In others it can open nothing now, as the account is worth less
        // than it owes, and hears so when such an order is due.
        self.waiting.retain(|w| {
            let stays = forced.iter().all(|p| p.instrument != w.order.instrument);
            if !stays {
                out.push(ExecutionEvent::Cancelled {
                    client_order_id: w.order.client_order_id.clone(),
                });
            }
            stays
        });
        for position in forced {
            let (instrument, qty) = (position.instrument.clone(), position.net_qty().abs());
            let (currency, cost_model) = self.terms.of(&instrument, now_ns);
            self.venue_seq = self.venue_seq.saturating_add(1);
            short.covers.push(ForcedCover {
                instrument: instrument.clone(),
                ts_ns: now_ns,
                qty,
                equity,
                owed: owed_value,
            });
            self.waiting.push(WaitingOrder {
                order: OpenOrder {
                    client_order_id: format!("{FORCED_ID}-{}", short.covers.len()),
                    instrument,
                    side: Side::Buy,
                    qty: Qty::new(qty),
                    order_type: OrderType::Market,
                    tif: TimeInForce::Ioc,
                    placed_ns: now_ns,
                    by_volume: None,
                },
                venue_order_id: format!("{FORCED_ID}-{}", self.venue_seq),
                currency,
                cost_model,
                eligible_ns: now_ns,
                first_day: None,
                limits_checked: false,
                closes_only: true,
                charged: None,
            });
        }
    }

    /// Dividends booked so far.
    #[must_use]
    pub fn dividend_payments(&self) -> &[DividendPayment] {
        &self.dividend_payments
    }

    /// Before `event` meets any order, so that only what was held over the close before counts.
    fn pay_dividends(&mut self, event: &MarketEvent, now_ns: i64) -> Result<(), EngineError> {
        let day = event_day(event, now_ns);
        self.today.start(&mut self.ledger, day);
        self.pay_for_borrowing(event)?;
        for dividend in self.dividends.take_due(event) {
            let paid = pay(&mut self.ledger, &dividend, first_price_ts_ns(event))?;
            self.dividend_payments.extend(paid);
        }
        Ok(())
    }

    /// Pay what went ex inside `event`, once its opening orders are filled.
    fn pay_dividends_within(&mut self, event: &MarketEvent) -> Result<(), EngineError> {
        for dividend in self.dividends.take_within(event) {
            let paid = pay(&mut self.ledger, &dividend, dividend.ex_ns)?;
            self.dividend_payments.extend(paid);
        }
        Ok(())
    }

    /// Cash, positions and fills.
    #[must_use]
    pub const fn ledger(&self) -> &PortfolioLedger {
        &self.ledger
    }

    /// Orders still waiting, in the order they were placed.
    #[must_use]
    pub fn open_orders(&self) -> Vec<OpenOrder> {
        self.waiting.iter().map(WaitingOrder::shown).collect()
    }

    /// How often each rule refused an order, cancel or amend, or stopped an order at its fill. That is
    /// one for each `Rejected` event sent, and for each order that the kill switch or the daily loss
    /// limit cancelled.
    #[must_use]
    pub const fn rejections(&self) -> &BTreeMap<String, usize> {
        &self.rejections
    }

    /// End expired orders, then fill the waiting ones that `event` reaches.
    ///
    /// While orders are matched a bar counts as its open, so nothing depends on the close before
    /// the bar has reached it. Afterwards the last price is the close.
    pub fn on_market(&mut self, event: &MarketEvent, now_ns: i64) -> Vec<ExecutionEvent> {
        self.on_price(&event.clone().into(), now_ns)
    }

    /// [`Self::on_market`] for a price of which more is known.
    pub(crate) fn on_price(&mut self, price: &NewPrice, now_ns: i64) -> Vec<ExecutionEvent> {
        let mut shown = Shown {
            whole: price.whole,
            ..Shown::new(price.event.clone(), now_ns)
        };
        self.open(std::slice::from_mut(&mut shown));
        self.close(&mut shown);
        self.current = Some(shown.seen);
        shown.executions
    }

    /// [`Self::on_market`] for prices that count at the same moment. Orders meet them in the order they
    /// were placed, whichever price is named first. Quotes are acted on at `now_ns`, bars at their close.
    pub(crate) fn on_prices(&mut self, prices: &[NewPrice], now_ns: i64) -> Vec<ExecutionEvent> {
        let mut shown: Vec<_> = prices
            .iter()
            .map(|price| {
                let now_ns = match &price.event {
                    MarketEvent::Bar(bar) => bar.close_ts_ns,
                    _ => now_ns,
                };
                Shown {
                    opened_ns: price.opened_ns,
                    whole: price.whole,
                    ..Shown::new(price.event.clone(), now_ns)
                }
            })
            .collect();
        self.open(&mut shown);
        let mut executions = Vec::new();
        for mut one in shown {
            self.close(&mut one);
            executions.append(&mut one.executions);
            self.current = Some(one.seen);
        }
        executions
    }

    /// Fill orders from `bars`, which all open now, before any of them has closed: a fill at the
    /// open must not know a close that comes later, not even that of another instrument. Each bar
    /// closes when [`Broker::on_market`] is given the first one with its close time.
    pub(crate) fn begin_bars<'a>(
        &mut self,
        bars: impl Iterator<Item = &'a Bar>,
    ) -> Result<(), EngineError> {
        let mut shown: Vec<_> = bars
            .map(|bar| Shown::new(MarketEvent::Bar(bar.clone()), bar.close_ts_ns))
            .collect();
        if let Some(first) = shown.first() {
            let mut untold = std::mem::take(&mut self.untold);
            self.cover_when_due(&first.event, &mut untold);
            self.untold = untold;
        }
        for bar in &shown {
            self.pay_dividends(&bar.event, bar.now_ns)?;
        }
        self.open(&mut shown);
        self.begun.append(&mut shown);
        Ok(())
    }

    /// End expired orders, take in every first price of `shown`, then match the waiting orders.
    fn open(&mut self, shown: &mut [Shown]) {
        for s in &mut *shown {
            let day = event_day(&s.event, s.now_ns);
            self.today.start(&mut self.ledger, day);
            self.expire_day_orders(None, first_price_ts_ns(&s.event), &mut s.executions);
            let [date, _] = self.today.dates(&s.event, s.now_ns);
            let [price, _] = first_and_last(&s.event);
            self.note_price(s.event.instrument(), price, date);
            if let (Some(volume), MarketEvent::Bar(bar)) = (&mut self.volume, &mut s.seen) {
                // Before the bar has what orders may take in place of its volume.
                s.limit = volume.limit_day(bar);
                s.traded = volume.begin(bar);
            }
        }
        let mut waiting = std::mem::take(&mut self.waiting);
        let mut turns: Vec<usize> = (0..waiting.len()).collect();
        if shown.len() > 1 {
            // What trades at the open comes before what the bars may only reach later.
            turns.sort_by_key(|&n| !waiting[n].is_one_shot());
        }
        let mut waits = vec![true; waiting.len()];
        for n in turns {
            let order = &mut waiting[n];
            let own = |s: &&mut Shown| *s.event.instrument() == order.order.instrument;
            let Some(s) = shown.iter_mut().find(own) else {
                continue;
            };
            // As in a backtest, orders trade in the regular session only.
            if matches!(&s.event, MarketEvent::Tick(t) if t.session != SessionState::Regular) {
                continue;
            }
            if order.limited_by().is_some() {
                let times = (s.now_ns, s.opened_ns, s.whole);
                let (event, out) = (&s.event, &mut s.executions);
                self.meet_in_turn(n, &mut waiting, &mut waits, event, times, out);
                continue;
            }
            let first_ts_ns = first_price_ts_ns(&s.event);
            if first_ts_ns >= order.eligible_ns && !s.traded {
                if let (OrderType::Market, Some(v)) = (order.order.order_type, &mut self.volume) {
                    v.hold_up(&order.venue_order_id, first_ts_ns);
                }
            } else if first_ts_ns >= order.eligible_ns {
                let day = session_day(&order.order.instrument, first_ts_ns);
                order.first_day.get_or_insert(day);
                let times = (s.now_ns, s.opened_ns);
                if s.limit.stops(order.order.side) {
                    waits[n] = self.meet_locked(order, &s.seen, times, &mut s.executions);
                    continue;
                }
                let (was, before) = (order.order.order_type, s.executions.len());
                waits[n] = self.meet(order, &mut s.seen, times, &mut s.executions);
                // Its limit counts from now on, and a paper order is shown the prices from before again.
                if matches!(was, OrderType::StopLimit { .. }) && order.order.order_type != was {
                    order.eligible_ns = order.eligible_ns.max(s.event.ts_ns());
                }
                let filled = |e: &ExecutionEvent| matches!(e, ExecutionEvent::Filled(_));
                if let (LimitDay::Unsure, Some(v)) = (s.limit, &mut self.volume)
                    && s.executions[before..].iter().any(filled)
                {
                    v.note_unsure_limit();
                }
            }
        }
        let mut waits = waits.into_iter();
        waiting.retain(|_| waits.next() == Some(true));
        self.waiting = waiting;
    }

    /// Show `bars` to the orders that the volume limits, and to no others. They are not the newest
    /// prices, so they value nothing.
    ///
    /// With `exits_only` those that can add to a position do not see them.
    pub(crate) fn count_volume(
        &mut self,
        bars: &[NewPrice],
        exits_only: bool,
    ) -> Vec<ExecutionEvent> {
        let mut out = Vec::new();
        let mut waiting = std::mem::take(&mut self.waiting);
        let mut waits = vec![true; waiting.len()];
        for n in 0..waiting.len() {
            let order = &waiting[n];
            if order.limited_by().is_none() || (exits_only && !self.is_exit(order)) {
                continue;
            }
            for bar in bars {
                let event = &bar.event;
                if waits[n] && *event.instrument() == waiting[n].order.instrument {
                    let times = (event.ts_ns(), bar.opened_ns, bar.whole);
                    self.meet_in_turn(n, &mut waiting, &mut waits, event, times, &mut out);
                }
            }
        }
        let mut waits = waits.into_iter();
        waiting.retain(|_| waits.next() == Some(true));
        self.waiting = waiting;
        out
    }

    /// Whether a waiting order can only reduce a position. The fill of one marked `closes_only` is cut to
    /// what is held.
    pub(crate) fn is_exit(&self, waiting: &WaitingOrder) -> bool {
        let order = &waiting.order;
        let held = self.ledger.position(&order.instrument);
        waiting.closes_only
            || held.is_some_and(|p| order.qty.as_decimal() <= p.closable_qty(order.side))
    }

    /// [`Self::meet_by_volume`] for order `n` of `waiting`, of which those marked in `waits` still wait.
    fn meet_in_turn(
        &mut self,
        n: usize,
        waiting: &mut [WaitingOrder],
        waits: &mut [bool],
        event: &MarketEvent,
        times: (i64, Option<i64>, Option<LimitedBy>),
        out: &mut Vec<ExecutionEvent>,
    ) {
        self.ahead = self.ahead_of(n, waiting, waits);
        let before = out.len();
        waits[n] = self.meet_by_volume(&mut waiting[n], event, times, out);
        self.ahead = Ahead::default();
        let others = waiting.iter_mut().enumerate();
        let others = others.filter(|(other, _)| *other != n && waits[*other]);
        take_volume(&out[before..], event, others.map(|(_, order)| order));
    }

    /// [`Self::on_price`] for the orders that only reduce a position. The others do not see the price and go
    /// on waiting.
    pub(crate) fn on_price_for_exits(
        &mut self,
        price: &NewPrice,
        now_ns: i64,
    ) -> Vec<ExecutionEvent> {
        let (mut out, mut stay) = (Vec::new(), Vec::new());
        let mut rest = VecDeque::from(std::mem::take(&mut self.waiting));
        // One at a time: after a fill, the next may no longer be an exit.
        while let Some(order) = rest.pop_front() {
            let own = order.order.instrument == *price.event.instrument();
            if !own || !self.is_exit(&order) {
                stay.push(order);
                continue;
            }
            self.waiting = vec![order];
            let got = self.on_price(price, now_ns);
            take_volume(&got, &price.event, stay.iter_mut().chain(&mut rest));
            out.extend(got);
            stay.append(&mut self.waiting);
        }
        self.waiting = stay;
        out
    }

    fn ahead_of(&self, n: usize, waiting: &[WaitingOrder], waits: &[bool]) -> Ahead {
        let order = &waiting[n];
        let earlier = waiting[..n].iter().zip(waits);
        let mut earlier = earlier.filter(|(w, waits)| **waits && w.limited_by().is_some());
        Ahead {
            reserved: self.reserved_for(earlier.clone().map(|(w, _)| w), order),
            same_share: earlier.any(|(w, _)| w.order.instrument == order.order.instrument),
        }
    }

    /// What the buys among `earlier` that have a price but are not booked yet can cost, when `order` pays
    /// from the same cash.
    fn reserved_for<'a>(
        &self,
        earlier: impl Iterator<Item = &'a WaitingOrder>,
        order: &WaitingOrder,
    ) -> Decimal {
        if order.order.side == Side::Sell {
            return Decimal::ZERO;
        }
        let cost = |w: &WaitingOrder| {
            let (priced, qty) = (w.priced()?, w.order.qty);
            let costs = w.cost_model.for_size(qty);
            let price = costs.try_fill_price(Side::Buy, priced.price)?;
            let (fee, _) = w.fee(price, qty, priced.got_ns)?;
            let cost = price.as_decimal().checked_mul(qty.as_decimal())?;
            cost.checked_add(fee.amount)
        };
        let buys = earlier.filter(|w| w.order.side == Side::Buy && w.currency == order.currency);
        buys.filter_map(cost).sum()
    }

    /// Show an event to a market order that the volume limits. Returns whether it goes on waiting.
    ///
    /// The first price it meets is its price, as the open is in a backtest. What it gets of it depends
    /// on the volume of the whole day or bar, which only the finished bar tells. An order for less than
    /// what was traded so far lets through is certain to fill whole, so it does not wait for that.
    fn meet_by_volume(
        &mut self,
        order: &mut WaitingOrder,
        event: &MarketEvent,
        (now_ns, opened_ns, whole): (i64, Option<i64>, Option<LimitedBy>),
        out: &mut Vec<ExecutionEvent>,
    ) -> bool {
        let instrument = order.order.instrument.clone();
        let by = order.limited_by().unwrap_or(LimitedBy::Day);
        let minute = match event {
            MarketEvent::Bar(bar) => match says(by, bar, whole) {
                Says::All => return self.meet_whole_bar(order, bar, (now_ns, opened_ns), out),
                Says::Nothing => return true,
                Says::Some => Some(bar),
            },
            _ => None,
        };
        let first_ts_ns = first_price_ts_ns(event);
        let period = period_of(by, &instrument, first_ts_ns);
        let priced_in = |order: &WaitingOrder| {
            let priced = order.priced()?;
            Some(period_of(by, &instrument, priced.ts_ns))
        };
        // The bar of the day it was priced on can come after the first price of the next one, above all where
        // trading never stops. So a price stays until a whole bar has settled it.
        if order.priced().is_none() && first_ts_ns >= order.eligible_ns {
            let price = match event {
                MarketEvent::Bar(bar) => Some(bar.open),
                MarketEvent::Tick(tick) => Some(tick_price(tick, order.order.side)),
                MarketEvent::BookSnapshot(book) => match order.order.side {
                    Side::Buy => book.best_ask(),
                    Side::Sell => book.best_bid(),
                },
            };
            let Some(price) = price else {
                return true;
            };
            if let Some(reason) = self.halts(order) {
                return self.stop_adding(order, &Blocked::Halted(reason), out);
            }
            order
                .first_day
                .get_or_insert(session_day(&instrument, first_ts_ns));
            let got_ns = if minute.is_some() {
                first_ts_ns
            } else {
                now_ns
            };
            if let Some(size) = &mut order.cost_model.size {
                size.priced = Some(Priced {
                    price,
                    ts_ns: first_ts_ns,
                    got_ns,
                    opened_ns,
                });
            }
        }
        // After an amendment the minutes go on counting while there is no new price.
        let counts = |_: &&Bar| priced_in(order).is_none_or(|priced| priced == period);
        let Some(minute) = minute.filter(counts) else {
            return true;
        };
        let Some(size) = &mut order.cost_model.size else {
            return true;
        };
        size.count(period, minute);
        let allowed = size.allowed_so_far(&instrument, period);
        self.fill_so_far(order, allowed, now_ns, out)
    }

    /// Whether the kill switch or the daily loss limit stops an order that opens or adds to a position. They are
    /// asked when it gets its price, as in a backtest, and once more when it is booked.
    fn halts(&self, order: &WaitingOrder) -> Option<RiskRejectReason> {
        let OpenOrder {
            instrument, side, ..
        } = &order.order;
        let held = self.held(instrument);
        let closes = !held.is_zero() && held.is_sign_negative() == (*side == Side::Buy);
        if closes || self.unpriced_holding(order.currency).is_some() {
            return None;
        }
        let (ledger, marks) = (&self.ledger, &self.last_prices);
        let halted = self
            .gate
            .check_halted(instrument, order.currency, ledger, marks);
        halted.err()
    }

    /// Book an order that has its price when `allowed`, what it may take of the volume so far, covers all of
    /// it. Returns whether it goes on waiting.
    fn fill_so_far(
        &mut self,
        order: &mut WaitingOrder,
        allowed: Decimal,
        now_ns: i64,
        out: &mut Vec<ExecutionEvent>,
    ) -> bool {
        let Some(priced) = order.priced().cloned() else {
            return true;
        };
        let (side, qty) = (order.order.side, order.order.qty);
        let wanted = if order.closes_only {
            qty.as_decimal()
                .min(self.held(&order.order.instrument).abs())
        } else {
            qty.as_decimal()
        };
        // A buy before it can be what it sells.
        if allowed < wanted || self.ahead.same_share {
            return true;
        }
        let instrument = &order.order.instrument;
        let day = session_day(instrument, priced.ts_ns);
        let size = order.cost_model.size.as_ref();
        if size.is_some_and(|size| size.may_be_locked(instrument, day, side)) {
            return true;
        }
        if self.ahead.reserved > Decimal::ZERO {
            // How much cash the buys before it leave is known only when they are booked.
            let at_ns = paid_at(priced.opened_ns, order, priced.got_ns);
            let price = order.cost_model.for_size(qty);
            let price = price.try_fill_price(side, priced.price);
            let payable = price.and_then(|p| self.payable_qty(order, p, qty, at_ns).ok());
            if payable.is_none_or(|payable| payable < qty) {
                return true;
            }
        }
        let bar = Bar {
            instrument: order.order.instrument.clone(),
            open_ts_ns: priced.got_ns,
            close_ts_ns: priced.got_ns,
            open: priced.price,
            high: priced.price,
            low: priced.price,
            close: priced.price,
            volume: allowed,
        };
        let times = (now_ns, priced.opened_ns);
        self.meet(order, &mut MarketEvent::Bar(bar), times, out)
    }

    /// Fill an order from the bar whose volume limits it, at the price it got in that bar or else at its
    /// open. Returns whether it, or the rest of it, goes on waiting for a later bar.
    fn meet_whole_bar(
        &mut self,
        order: &mut WaitingOrder,
        bar: &Bar,
        (now_ns, opened_ns): (i64, Option<i64>),
        out: &mut Vec<ExecutionEvent>,
    ) -> bool {
        let (open_ns, end_ns) = (bar.open_ts_ns, bar.close_ts_ns);
        let priced = order
            .priced()
            .filter(|p| (open_ns..=end_ns).contains(&p.ts_ns));
        let (mut seen, mut opened_ns) = (bar.clone(), opened_ns);
        match priced {
            Some(priced) => {
                (seen.open, seen.open_ts_ns) = (priced.price, priced.got_ns);
                opened_ns = priced.opened_ns;
            }
            None if open_ns < order.eligible_ns => return true,
            // It has no price yet, or one of a day whose bar the venue does not have. A backtest never sees
            // such a day, so there the order fills at this open too.
            None => {}
        }
        let instrument = order.order.instrument.clone();
        let (wanted, by) = (order.order.qty, order.limited_by());
        let day = session_day(&instrument, open_ns);
        order.first_day.get_or_insert(day);
        let Some(size) = &mut order.cost_model.size else {
            return true;
        };
        let taken = by.map(|by| volume_key(by, &MarketEvent::Bar(bar.clone())));
        let taken = taken.map_or(Decimal::ZERO, |of| size.taken_of(of));
        let side = order.order.side;
        let limit = size.limit_day(bar);
        if limit.stops(side) {
            let keep = self.meet_locked(order, &MarketEvent::Bar(seen), (now_ns, opened_ns), out);
            let limit = match side {
                Side::Buy => "upper limit, where nobody sold",
                Side::Sell => "lower limit, where nobody bought",
            };
            self.notes.push(format!(
                "the order for {} {instrument} did not fill: the share was locked at its {limit}. {}",
                wanted.as_decimal().normalize(),
                if keep {
                    "The order goes on at the next open"
                } else {
                    "The order was cancelled"
                }
            ));
            if !keep {
                return false;
            }
        } else if size.begin(&mut seen) {
            seen.volume = (seen.volume - taken).max(Decimal::ZERO);
            let allowed = seen.volume;
            let times = (now_ns, opened_ns);
            let before = out.len();
            let keep = self.meet(order, &mut MarketEvent::Bar(seen), times, out);
            let filled = |e: &ExecutionEvent| matches!(e, ExecutionEvent::Filled(_));
            if limit == LimitDay::Unsure && out[before..].iter().any(filled) {
                self.notes.push(format!(
                    "the order for {} {instrument} filled on a day with one price only. The day before is missing \
                     or was a holiday, so it is not known whether the share was locked at its price limit",
                    wanted.as_decimal().normalize()
                ));
            }
            let of_what = match by {
                Some(LimitedBy::Day) => "that day",
                Some(LimitedBy::Week) => "that week",
                _ => "in that bar",
            };
            let short = allowed < wanted.as_decimal();
            // A sale of less than was ordered can also be one of all that was left.
            if short && (keep || order.order.side == Side::Buy) {
                self.notes.push(format!(
                    "the order for {} {instrument} could get at most {} of them: a tenth of what was traded {of_what}. {}",
                    wanted.as_decimal().normalize(),
                    allowed.normalize(),
                    if keep {
                        "The rest goes on at the next open"
                    } else {
                        "The rest was cancelled"
                    }
                ));
            }
            if !keep {
                return false;
            }
            // A holding without a price: nothing was decided, so this bar can still fill it.
            if !allowed.is_zero() && order.order.qty == wanted {
                return true;
            }
        }
        if let Some(size) = &mut order.cost_model.size {
            size.end(bar);
        }
        let next_ns = match by {
            // By its open: a venue can say that the bar of a day ends when the next one opens.
            Some(LimitedBy::Day) => next_session_day(&instrument, open_ns),
            // The closing prices of its last day are no prices of the next week.
            Some(LimitedBy::Week) => next_session_day(&instrument, end_ns),
            // Nor are they of the next part after the last one of a day.
            Some(LimitedBy::Part(_)) if is_last_part(&instrument, end_ns) => {
                next_session_day(&instrument, open_ns)
            }
            _ => end_ns.saturating_add(1),
        };
        order.eligible_ns = order.eligible_ns.max(next_ns);
        true
    }

    /// Take in the last price, and end the `Day` orders of a bar that ends a day.
    fn close(&mut self, shown: &mut Shown) {
        let event = &shown.event;
        let [_, date] = self.today.dates(event, shown.now_ns);
        let [_, price] = first_and_last(event);
        self.note_price(event.instrument(), price, date);
        if let MarketEvent::Bar(bar) = event {
            let next_ns = bar.close_ts_ns.saturating_add(BAR_END_SLACK_NS);
            self.expire_day_orders(Some(&bar.instrument), next_ns, &mut shown.executions);
            if let Some(volume) = &mut self.volume {
                volume.end(bar);
            }
        }
    }

    fn note_price(&mut self, instrument: &InstrumentId, price: Option<Price>, date: PriceDate) {
        if let Some(price) = price {
            // Under its newest name, which says what the feed quotes it in now.
            self.last_prices.remove(instrument);
            self.last_prices.insert(instrument.clone(), price);
            self.today.see(&mut self.ledger, instrument, price, date);
        }
    }

    /// Close the begun bars that end with `event`, if it is one of them.
    fn close_begun(&mut self, event: &MarketEvent) -> Result<(), EngineError> {
        let ends = |s: &Shown| s.event.ts_ns() == event.ts_ns();
        if !self
            .begun
            .iter()
            .any(|s| ends(s) && s.event.instrument() == event.instrument())
        {
            return Ok(());
        }
        self.pay_for_quiet(event)?;
        let (closing, begun) = std::mem::take(&mut self.begun).into_iter().partition(ends);
        self.begun = begun;
        for mut shown in closing {
            self.pay_within(&shown.event)?;
            self.close(&mut shown);
            self.untold.append(&mut shown.executions);
            self.closed.push(shown.event.instrument().clone());
        }
        Ok(())
    }

    /// Place, cancel or amend an order decided on the event last given to [`Self::on_market`].
    ///
    /// An error means the order could not be judged or priced, and nothing was changed.
    pub fn submit(
        &mut self,
        intent: &OrderIntent,
        now_ns: i64,
    ) -> Result<Vec<ExecutionEvent>, EngineError> {
        let day = order_day(self.current.as_ref(), now_ns);
        self.today.start(&mut self.ledger, day);
        self.submit_today(intent, now_ns)
    }

    /// [`Self::submit`] without a look at the date: the caller has begun the right day.
    pub(crate) fn submit_today(
        &mut self,
        intent: &OrderIntent,
        now_ns: i64,
    ) -> Result<Vec<ExecutionEvent>, EngineError> {
        let mut out = Vec::new();
        let id = intent.client_order_id();
        let found = self
            .waiting
            .iter()
            .position(|w| w.order.client_order_id == id);
        match (intent, found) {
            (
                OrderIntent::Submit {
                    client_order_id,
                    instrument,
                    side,
                    qty,
                    order_type,
                    tif,
                },
                None,
            ) => {
                let order = OpenOrder {
                    client_order_id: client_order_id.clone(),
                    instrument: instrument.clone(),
                    side: *side,
                    qty: *qty,
                    order_type: *order_type,
                    tif: *tif,
                    placed_ns: now_ns,
                    by_volume: None,
                };
                self.place(intent, order, now_ns, &mut out)?;
            }
            // The broker buys these shares back, whatever the strategy wants.
            (OrderIntent::Cancel { .. } | OrderIntent::Amend { .. }, Some(i))
                if is_forced(&self.waiting[i]) =>
            {
                self.reject(id, "the shares are bought back for the account", &mut out);
            }
            (OrderIntent::Submit { .. }, Some(_)) => {
                self.reject(id, "an open order already has this id", &mut out);
            }
            (OrderIntent::Cancel { .. }, Some(i)) => {
                self.waiting.remove(i);
                out.push(ExecutionEvent::Cancelled {
                    client_order_id: id.to_string(),
                });
            }
            (OrderIntent::Amend { .. }, Some(i)) => self.amend(i, intent, now_ns, &mut out)?,
            (OrderIntent::Cancel { .. } | OrderIntent::Amend { .. }, None) => {
                self.reject(id, "order not found", &mut out);
            }
        }
        Ok(out)
    }

    /// End the purchases of the strategy, because `limit` was reached. Sales go on, also those that wait. Returns
    /// what became of the orders that wait.
    pub(crate) fn stop_buying(&mut self, limit: LossLimit) -> Vec<ExecutionEvent> {
        self.stopped = Some(limit);
        let (mut out, mut left) = (Vec::new(), BTreeMap::new());
        for mut order in std::mem::take(&mut self.waiting) {
            let side = order.order.side;
            if side == Side::Sell && !self.allow_short {
                self.waiting.push(order);
                continue;
            }
            // What several orders together can still close. The rest of the last one would open a new position.
            let instrument = order.order.instrument.clone();
            let held = self.held(&instrument);
            let left = left.entry(instrument).or_insert(held);
            let closes = !left.is_zero() && left.is_sign_negative() == (side == Side::Buy);
            if closes {
                let qty = order.order.qty.as_decimal().min(left.abs());
                *left += side.sign() * qty;
                order.order.qty = Qty::new(qty);
                self.waiting.push(order);
            } else {
                out.push(ExecutionEvent::Cancelled {
                    client_order_id: order.order.client_order_id,
                });
            }
        }
        out
    }

    /// Cancel the `Day` orders whose day is over at `now_ns`, for one instrument or for all.
    fn expire_day_orders(
        &mut self,
        only: Option<&InstrumentId>,
        now_ns: i64,
        out: &mut Vec<ExecutionEvent>,
    ) {
        self.waiting.retain(|w| {
            let ended = w.order.tif == TimeInForce::Day
                && w.first_day
                    .is_some_and(|day| day < session_day(&w.order.instrument, now_ns))
                && only.is_none_or(|instrument| w.order.instrument == *instrument);
            if ended {
                out.push(ExecutionEvent::Cancelled {
                    client_order_id: w.order.client_order_id.clone(),
                });
            }
            !ended
        });
    }

    /// End the `Day` orders that the date alone shows to be over, for an order sent without a
    /// market event before it. `today` is the earliest day a coming price can be from.
    ///
    /// An order that never saw a price may still be waiting for the market to open, so it ends
    /// only once no closure can explain that.
    pub(crate) fn end_stale_day_orders(&mut self, today: i64) {
        self.waiting.retain(|w| {
            let last_day = w.first_day.unwrap_or_else(|| {
                utc_day_index(w.order.placed_ns).saturating_add(LONGEST_CLOSURE_DAYS)
            });
            w.order.tif != TimeInForce::Day || last_day >= today
        });
    }

    /// [`Self::meet`] on a day on which the share is locked at its price limit and nobody takes the other side of
    /// the order. It is treated like one that finds the volume used up: a buy ends, and a sale goes on.
    fn meet_locked(
        &mut self,
        order: &mut WaitingOrder,
        seen: &MarketEvent,
        times: (i64, Option<i64>),
        out: &mut Vec<ExecutionEvent>,
    ) -> bool {
        let mut nothing = seen.clone();
        if let MarketEvent::Bar(bar) = &mut nothing {
            bar.volume = Decimal::ZERO;
        }
        let (order_type, qty) = (order.order.order_type, order.order.qty);
        // A price that the order does not accept would not have filled it anyway.
        if !matches!(
            self.match_seen(order, order_type, qty, &mut nothing.clone()),
            Ok(Match::Fill { .. })
        ) {
            return self.meet(order, &mut nothing, times, out);
        }
        if let Some(volume) = &mut self.volume {
            volume.note_locked(&order.order, &order.venue_order_id, first_price_ts_ns(seen));
        }
        if self.rest_waits(order) {
            order.order.order_type = once_reached(order_type);
            return true;
        }
        out.push(ExecutionEvent::Cancelled {
            client_order_id: order.order.client_order_id.clone(),
        });
        false
    }

    /// Match a waiting order against `seen`. Returns whether it goes on waiting.
    ///
    /// The order size and position limits are applied when an order is placed, to the price it was
    /// expected to get. An entry that passed them fills whatever the gap to its real price: the
    /// limits bound its quantity, and refusing it for a small move would make them a lottery. An
    /// order accepted as an exit skipped them, so a fill that does more than reduce is checked at
    /// its real price.
    fn meet(
        &mut self,
        order: &mut WaitingOrder,
        seen: &mut MarketEvent,
        (now_ns, opened_ns): (i64, Option<i64>),
        out: &mut Vec<ExecutionEvent>,
    ) -> bool {
        let OpenOrder {
            client_order_id,
            instrument,
            side,
            qty,
            order_type,
            tif,
            ..
        } = order.order.clone();
        let mut left = seen.clone();
        let (mut price, mut fill_qty) = match self.match_seen(order, order_type, qty, &mut left) {
            Ok(Match::Fill { qty, .. }) if qty.as_decimal().is_zero() => {
                self.note_cut(order, seen);
                if self.rest_waits(order) {
                    order.order.order_type = once_reached(order_type);
                    return true;
                }
                out.push(ExecutionEvent::Cancelled { client_order_id });
                return false;
            }
            Ok(Match::Fill { price, qty }) => (price, qty),
            Ok(Match::Rest(_)) if order.is_one_shot() => {
                out.push(ExecutionEvent::Cancelled { client_order_id });
                return false;
            }
            Ok(Match::Rest(rests_as)) => {
                order.order.order_type = rests_as;
                // The stop of a stop-limit was reached, but not its limit. A halt ends it as if it had filled.
                let reached = rests_as != order_type;
                return match reached.then(|| self.halts(order)).flatten() {
                    Some(why) => self.stop_adding(order, &Blocked::Halted(why), out),
                    None => true,
                };
            }
            Err(e) => {
                self.reject(&client_order_id, &e.to_string(), out);
                return false;
            }
        };

        order.order.order_type = once_triggered(order_type);
        let held = self.held(&instrument);
        let Some(after) = held.checked_add(side.sign() * fill_qty.as_decimal()) else {
            let overflow = EngineError::Overflow("position quantity");
            self.reject(&client_order_id, &overflow.to_string(), out);
            return false;
        };
        let mut blocked = None;
        if !is_strictly_reducing(held, after)
            && let Err(why) = self.may_add_risk(order, price, fill_qty, after)
        {
            // Trade only what closes the position: refusing it all would take away an exit the
            // holder was promised, and filling it all would open more than the limits allow.
            let closes = Qty::new(held.abs());
            let opposite = held.is_sign_negative() == (side == Side::Buy);
            left = seen.clone();
            match self.match_seen(order, order_type, closes, &mut left) {
                Ok(Match::Fill { price: p, qty }) if opposite && !held.is_zero() => {
                    (price, fill_qty) = (p, qty);
                }
                _ => return self.stop_adding(order, &why, out),
            }
            // Without a price the rest is not refused, so it goes on waiting if it can.
            if !matches!(why, Blocked::NoPrice) {
                order.order.qty = closes;
                blocked = Some(why);
            }
        }
        // A bar's close time can fall on the day after it traded, as with Yahoo's daily bars.
        let filled_ns = match seen {
            MarketEvent::Bar(bar) => bar.open_ts_ns,
            _ => now_ns,
        };
        let paid_ns = paid_at(opened_ns, order, filled_ns);
        let payable = match self.payable_qty(order, price, fill_qty, paid_ns) {
            Ok(payable) => payable,
            Err(e) => {
                self.reject(&order.order.client_order_id, &e.to_string(), out);
                return false;
            }
        };
        if payable < fill_qty {
            left = seen.clone();
            match self.match_seen(order, order_type, payable, &mut left) {
                Ok(Match::Fill { price: p, qty })
                    if !payable.as_decimal().is_zero() && tif != TimeInForce::Fok =>
                {
                    (price, fill_qty) = (p, qty);
                }
                _ => return self.stop_adding(order, &Blocked::unpaid(side), out),
            }
            order.order.qty = payable;
            blocked = Some(Blocked::unpaid(side));
        }
        let cut = blocked.is_none() && fill_qty < qty;
        if cut {
            self.note_cut(order, seen);
        }
        match self.settle(order, price, fill_qty, filled_ns, out) {
            Ok(keep) => {
                *seen = left;
                if let (Some(volume), MarketEvent::Bar(bar)) = (&mut self.volume, seen) {
                    bar.volume = (bar.volume - fill_qty.as_decimal()).max(Decimal::ZERO);
                    volume.note_fill(&order.venue_order_id, &bar.instrument, fill_qty);
                    if cut {
                        order.order.order_type = once_reached(order_type);
                    }
                }
                match blocked {
                    Some(why) => self.stop_adding(order, &why, out),
                    None => keep,
                }
            }
            Err(e) => {
                self.reject(&order.order.client_order_id, &e.to_string(), out);
                false
            }
        }
    }

    /// Match `qty` of a waiting order against `seen`: no more than the volume lets through, at the
    /// price for that size. A fill of nothing means that the price was reached, but the volume is
    /// used up or too small for a `Fok` order.
    fn match_seen(
        &self,
        waiting: &WaitingOrder,
        order_type: OrderType,
        mut qty: Qty,
        seen: &mut MarketEvent,
    ) -> Result<Match, EngineError> {
        let (order, costs) = (&waiting.order, &waiting.cost_model);
        let (side, tif) = (order.side, order.tif);
        let MarketEvent::Bar(bar) = &*seen else {
            return match_waiting(order_type, side, qty, tif, seen, &costs.for_size(qty));
        };
        let limited = match &self.volume {
            Some(volume) => volume.is_known(&order.instrument),
            None => waiting.limited_by().is_some(),
        };
        if limited && bar.volume < qty.as_decimal() {
            qty = Qty::new(if tif == TimeInForce::Fok {
                Decimal::ZERO
            } else {
                bar.volume
            });
        }
        let costs = match &self.volume {
            Some(volume) => Cow::Owned(volume.costs(&order.instrument, qty, costs)),
            None => costs.for_size(qty),
        };
        match_waiting(order_type, side, qty, tif, seen, &costs)
    }

    /// Whether what the volume left of an order goes on waiting. An `Ioc` market order that closes a
    /// position does too: strategies send their exits that way and may signal them only once.
    fn rest_waits(&self, waiting: &WaitingOrder) -> bool {
        let order = &waiting.order;
        let exit = waiting.closes_only && order.order_type == OrderType::Market;
        (self.volume.is_some() || waiting.limited_by().is_some())
            && match order.tif {
                TimeInForce::Day | TimeInForce::Gtc => true,
                TimeInForce::Ioc => exit,
                TimeInForce::Fok => false,
            }
    }

    fn note_cut(&mut self, waiting: &WaitingOrder, seen: &MarketEvent) {
        if let (Some(volume), MarketEvent::Bar(bar)) = (&mut self.volume, seen) {
            let order = &waiting.order;
            let cut = CutOrder {
                client_order_id: order.client_order_id.clone(),
                venue_order_id: waiting.venue_order_id.clone(),
                instrument: order.instrument.clone(),
                side: order.side,
                qty: order.qty,
                filled: Qty::new(Decimal::ZERO),
                price: bar.open,
            };
            volume.note_cut(cut, bar.open_ts_ns);
        }
    }

    /// Whether `order` repeats a market order that an earlier event left waiting. A strategy sees
    /// only its holding, so while an exit takes several bars it can ask for the same again.
    fn repeats_unfinished(&self, order: &OpenOrder, costs: &CostModel) -> bool {
        let limited = costs.size.as_ref().and_then(OrderSize::limited_by);
        // A paper account can have the orders of several strategies.
        let own = |w: &WaitingOrder| {
            strategy_of(&w.order.client_order_id) == strategy_of(&order.client_order_id)
        };
        order.order_type == OrderType::Market
            && self.waiting.iter().any(|w| {
                (self.volume.is_some() || (limited.is_some() && w.limited_by().is_some() && own(w)))
                    && w.order.instrument == order.instrument
                    && w.order.side == order.side
                    && w.order.order_type == OrderType::Market
                    && w.order.placed_ns < order.placed_ns
            })
    }

    /// Cash that a buy at `at_ns` may spend. Sales and dividends of the same moment do not count yet:
    /// the orders of one open fill one after the other, so the answer would depend on their order.
    fn free_cash(&self, currency: Currency, at_ns: i64) -> Option<Decimal> {
        // Fills are in the order they were booked. An order that filled at a bar's open can follow one
        // that filled at an earlier close, so look a day further back than needed. On paper an order whose
        // prices came days late can follow any other, so there all of them count.
        let recent =
            |ts_ns: i64| !self.today.complete || ts_ns >= at_ns.saturating_sub(NS_PER_UTC_DAY);
        let fills = self.ledger.fills.iter().rev();
        let cash = fills
            .take_while(|f| recent(f.ts_ns))
            .filter(|f| f.ts_ns >= at_ns && f.side == Side::Sell && f.fee.currency == currency)
            .try_fold(self.ledger.cash_balance(currency).amount, |cash, f| {
                let sold = f
                    .fill_price
                    .as_decimal()
                    .checked_mul(f.fill_qty.as_decimal())?;
                // Charges can be more than a small sale brings. Those are gone already.
                cash.checked_sub(sold.checked_sub(f.fee.amount)?.max(Decimal::ZERO))
            })?;
        let paid = self.dividend_payments.iter().rev();
        paid.take_while(|p| p.ts_ns >= at_ns)
            .filter(|p| p.cash > Decimal::ZERO)
            .filter(|p| {
                self.ledger
                    .position(&p.instrument)
                    .is_none_or(|own| own.currency == currency)
            })
            .try_fold(cash, |cash, p| cash.checked_sub(p.cash))
    }

    /// How much of `qty` more shares may be owed after a sale at `price`: all together may be worth no more than
    /// the account, slippage and charges paid. What a purchase of the same moment frees does not count
    /// yet, like the money of a sale.
    fn sellable_short(
        &self,
        waiting: &WaitingOrder,
        price: Price,
        qty: Qty,
        at_ns: i64,
    ) -> Result<Qty, EngineError> {
        let overflow = || EngineError::Overflow("short sale");
        let instrument = &waiting.order.instrument;
        let equity = self.ledger.equity(waiting.currency, &self.last_prices)?;
        let owed = self.ledger.owed(waiting.currency, &self.last_prices);
        let recent = |ts_ns: i64| ts_ns >= at_ns.saturating_sub(NS_PER_UTC_DAY);
        let fills = self.ledger.fills.iter().rev();
        let bought = fills
            .take_while(|f| recent(f.ts_ns))
            .filter(|f| f.ts_ns >= at_ns && f.side == Side::Buy)
            .try_fold(Decimal::ZERO, |sum, f| {
                let price = f.fill_price.as_decimal();
                sum.checked_add(price.checked_mul(f.fill_qty.as_decimal())?)
            });
        let used = owed.zip(bought).and_then(|(a, b)| a.checked_add(b));
        let room = used.and_then(|used| equity.checked_sub(used));
        let room = room.ok_or_else(overflow)?;
        // Each share is owed at the market price, and sold for less than that.
        let mark = self.last_prices.get(instrument).copied().unwrap_or(price);
        let mark = mark.max(price).as_decimal();
        let lost = mark.checked_sub(price.as_decimal());
        let each = lost.and_then(|lost| mark.checked_add(lost));
        let each = Price::try_new(each.ok_or_else(overflow)?)?;
        let fee = |qty| Some(waiting.fee(price, qty, at_ns)?.0);
        let step = quantity_step(instrument);
        let fits = most_payable(room.max(Decimal::ZERO), each, step, fee).ok_or_else(overflow)?;
        Ok(fits.min(qty))
    }

    /// How much of `qty` may trade: all of a sale, and of a buy what closes a short position or what
    /// the free cash pays for, charges included. Of a short sale what the account is worth enough for.
    fn payable_qty(
        &self,
        waiting: &WaitingOrder,
        price: Price,
        qty: Qty,
        at_ns: i64,
    ) -> Result<Qty, EngineError> {
        let order = &waiting.order;
        let overflow = || EngineError::Overflow("order cost");
        let held = self.held(&order.instrument);
        if order.side == Side::Sell && self.short.is_some() && held <= Decimal::ZERO {
            return self.sellable_short(waiting, price, qty, at_ns);
        }
        let closes = (-held).max(Decimal::ZERO);
        if order.side == Side::Sell || qty.as_decimal() <= closes {
            return Ok(qty);
        }
        let free = self
            .free_cash(waiting.currency, at_ns)
            .and_then(|free| free.checked_sub(self.ahead.reserved))
            .ok_or_else(overflow)?;
        let (fee, _) = waiting.fee(price, qty, at_ns).ok_or_else(overflow)?;
        let cost = price
            .as_decimal()
            .checked_mul(qty.as_decimal())
            .and_then(|c| c.checked_add(fee.amount))
            .ok_or_else(overflow)?;
        if cost <= free {
            return Ok(qty);
        }
        let step = quantity_step(&order.instrument);
        let fee = |qty| Some(waiting.fee(price, qty, at_ns)?.0);
        let fits = most_payable(free.max(Decimal::ZERO), price, step, fee).ok_or_else(overflow)?;
        Ok(Qty::new(fits.as_decimal().max(closes)))
    }

    /// Whether a fill at `price` that takes the position to `after` may add to it.
    fn may_add_risk(
        &mut self,
        waiting: &WaitingOrder,
        price: Price,
        qty: Qty,
        after: Decimal,
    ) -> Result<(), Blocked> {
        let order = &waiting.order;
        if !self.allow_short && order.side == Side::Sell && after < Decimal::ZERO {
            return Err(Blocked::NoShorts);
        }
        if self.unpriced_holding(waiting.currency).is_some() {
            return Err(Blocked::NoPrice);
        }
        let (ledger, marks) = (&self.ledger, &self.last_prices);
        self.gate
            .check_halted(&order.instrument, waiting.currency, ledger, marks)
            .map_err(Blocked::Halted)?;
        // Asked last, because a limit that is exceeded says more.
        let closes_only = if waiting.closes_only {
            Err(Blocked::ClosesOnly)
        } else {
            Ok(())
        };
        if waiting.limits_checked {
            return closes_only;
        }
        // The other waiting orders do not count here: each was checked with this one when placed.
        self.gate
            .check_order_with_working(
                &as_market(order, qty),
                Some(price),
                Decimal::ONE,
                waiting.currency,
                ledger,
                marks,
                Decimal::ZERO,
                Decimal::ZERO,
                0,
            )
            .map_err(Blocked::Limit)?;
        closes_only
    }

    /// Report an order that may not add to a position. Returns whether it goes on waiting.
    fn stop_adding(
        &mut self,
        order: &WaitingOrder,
        why: &Blocked,
        out: &mut Vec<ExecutionEvent>,
    ) -> bool {
        let id = &order.order.client_order_id;
        match why {
            // One that takes the next price has not had one yet: it cannot be told what the account is worth.
            Blocked::NoPrice if !order.is_one_shot() || self.waits_for_split(order.currency) => {
                return true;
            }
            Blocked::NoPrice | Blocked::Halted(_) => {
                if let Blocked::Halted(reason) = why {
                    *self.rejections.entry(reason.rule()).or_default() += 1;
                }
                out.push(ExecutionEvent::Cancelled {
                    client_order_id: id.clone(),
                });
            }
            Blocked::NoShorts => self.reject(id, "short selling disabled", out),
            Blocked::ClosesOnly => self.reject(
                id,
                "it was to close a position of which nothing is left, and does not open a new one",
                out,
            ),
            Blocked::Limit(reason) => self.refuse(id, reason, out),
            Blocked::NoCash => self.reject(id, NO_CASH, out),
            Blocked::NoSecurity => self.reject(id, NO_SECURITY, out),
        }
        false
    }

    /// Book a fill. Returns whether part of the order is left and goes on waiting.
    fn settle(
        &mut self,
        order: &mut WaitingOrder,
        price: Price,
        qty: Qty,
        filled_ns: i64,
        out: &mut Vec<ExecutionEvent>,
    ) -> Result<bool, EngineError> {
        let ends = order.is_one_shot() && !self.rest_waits(order);
        let (fee, charged) = order
            .fee(price, qty, filled_ns)
            .ok_or(EngineError::Overflow("order fee"))?;
        order.charged = Some(charged);
        let o = &mut order.order;
        let fill = Fill {
            client_order_id: o.client_order_id.clone(),
            venue_order_id: order.venue_order_id.clone(),
            instrument: o.instrument.clone(),
            side: o.side,
            fill_price: price,
            fill_qty: qty,
            fee,
            ts_ns: filled_ns,
        };
        let late = self.today.is_late(filled_ns);
        self.ledger
            .apply_dated_fill(&fill, order.currency, Decimal::ONE, late)?;
        out.push(ExecutionEvent::Filled(fill));
        let left = o.qty.as_decimal() - qty.as_decimal();
        if left <= Decimal::ZERO {
            return Ok(false);
        }
        if ends {
            out.push(ExecutionEvent::Cancelled {
                client_order_id: o.client_order_id.clone(),
            });
            return Ok(false);
        }
        o.qty = Qty::new(left);
        Ok(true)
    }

    fn place(
        &mut self,
        intent: &OrderIntent,
        order: OpenOrder,
        now_ns: i64,
        out: &mut Vec<ExecutionEvent>,
    ) -> Result<(), EngineError> {
        let id = order.client_order_id.clone();
        if self.stopped.is_some_and(|limit| limit.basket) {
            self.reject(&id, LOST_TOO_MUCH, out);
            return Ok(());
        }
        let (currency, cost_model) = self.terms.of(&order.instrument, now_ns);
        // While a share is bought back, the strategy does not sell it or buy the same again. In others it can
        // only open what the account is worth enough for.
        let forced = (self.waiting.iter().filter(|w| is_forced(w)))
            .any(|w| w.order.instrument == order.instrument);
        if forced || self.repeats_unfinished(&order, &cost_model) {
            out.push(ExecutionEvent::Cancelled {
                client_order_id: id,
            });
            return Ok(());
        }
        let reference = self.last_prices.get(&order.instrument).copied();
        let working = self.working_qty(&order.instrument, order.side, None)?;
        // An exit is not measured against the account's value, so no other holding holds it back.
        let sign = order.side.sign();
        let (signed, same_side) = (sign * order.qty.as_decimal(), sign * working);
        if !only_reduces(&self.ledger, &order.instrument, signed, same_side) {
            if self.stopped.is_some() && (order.side == Side::Buy || self.allow_short) {
                self.reject(&id, LOST_TOO_MUCH, out);
                return Ok(());
            }
            if let Some(unpriced) = self.unpriced_holding(currency) {
                return Err(unpriced);
            }
            // When everything in this currency is worth nothing or less, no limit can be a share of
            // it. Say what is missing.
            let worth = self.ledger.equity(currency, &self.last_prices);
            // A buy that only repeats a waiting exit is refused below, with the order to cancel.
            let exits = only_reduces(&self.ledger, &order.instrument, signed, Decimal::ZERO);
            if order.side == Side::Buy
                && !exits
                && self.ledger.cash_balance(currency).amount <= Decimal::ZERO
                && worth.is_ok_and(|worth| worth <= Decimal::ZERO)
            {
                self.reject(&id, NO_CASH, out);
                return Ok(());
            }
        }
        if let Err(reason) = self
            .gate
            .check_order_with_working(
                intent,
                reference,
                Decimal::ONE,
                currency,
                &self.ledger,
                &self.last_prices,
                order.side.sign() * working,
                order.side.sign() * working,
                now_ns,
            )
            .and_then(|()| self.check_working_weight(&order, working, currency))
        {
            self.refuse_new(&order, working, None, &reason, out);
            return Ok(());
        }
        if !self.allow_short && self.opens_short(&order)? {
            self.reject(&id, "short selling disabled", out);
            return Ok(());
        }

        self.venue_seq = self.venue_seq.saturating_add(1);
        let mut waiting = WaitingOrder {
            venue_order_id: format!("{}-{}", self.venue_prefix, self.venue_seq),
            currency,
            cost_model,
            eligible_ns: now_ns,
            first_day: None,
            limits_checked: reference.is_some()
                && !only_reduces(
                    &self.ledger,
                    &order.instrument,
                    order.side.sign() * order.qty.as_decimal(),
                    order.side.sign() * working,
                ),
            closes_only: self.closes_only(&order),
            charged: None,
            order,
        };
        let WaitingOrder { order, .. } = &waiting;
        let own = self
            .current
            .as_ref()
            .filter(|event| *event.instrument() == order.instrument);
        let one_shot = waiting.is_one_shot();
        let seen = match self.timing {
            FillTiming::NextOpen => own
                .filter(|event| !matches!(event, MarketEvent::Bar(_)))
                .cloned(),
            FillTiming::SameClose if one_shot => own.cloned().or_else(|| {
                reference.map(|price| price_quote(order.instrument.clone(), price, now_ns))
            }),
            FillTiming::SameClose => None,
        };
        let mut first_day = None;
        let keep = match seen {
            // Closing prices fill one-shot orders at once or not at all.
            None => self.timing == FillTiming::NextOpen || !one_shot,
            Some(mut seen) => {
                // This quote is a price the order could have had, so its day counts, unless the
                // quote is left over from an earlier day.
                let quoted = session_day(&order.instrument, first_price_ts_ns(&seen));
                let today = session_day(&order.instrument, now_ns);
                first_day = (quoted == today).then_some(quoted);
                let (order_type, side) = (order.order_type, order.side);
                let matched = match_now(
                    order_type,
                    side,
                    order.qty,
                    order.tif,
                    &mut seen,
                    &waiting.cost_model.for_size(order.qty),
                )?;
                match matched {
                    Match::Fill { price, qty } => {
                        // A waiting buy covers a sell that waits behind it, not one that fills now.
                        if !self.allow_short
                            && side == Side::Sell
                            && self.held(&order.instrument) < qty.as_decimal()
                        {
                            self.reject(&id, "short selling disabled", out);
                            return Ok(());
                        }
                        // The same the other way round: a strategy that sells short never owns a share.
                        if self.short.is_some()
                            && side == Side::Buy
                            && -self.held(&order.instrument) < qty.as_decimal()
                        {
                            self.reject(&id, ONLY_COVERS, out);
                            return Ok(());
                        }
                        if let Err(reason) =
                            self.check_executable(&waiting, price, qty, working, now_ns)
                        {
                            self.refuse_new(&waiting.order, working, None, &reason, out);
                            return Ok(());
                        }
                        if self.payable_qty(&waiting, price, qty, now_ns)? < qty {
                            let why = match side {
                                Side::Buy => NO_CASH,
                                Side::Sell => NO_SECURITY,
                            };
                            self.reject(&id, why, out);
                            return Ok(());
                        }
                        waiting.order.order_type = once_triggered(order_type);
                        let keep = self.settle(&mut waiting, price, qty, now_ns, out)?;
                        if self
                            .current
                            .as_ref()
                            .is_some_and(|event| event.instrument() == seen.instrument())
                        {
                            self.current = Some(seen);
                        }
                        if !keep {
                            return Ok(());
                        }
                        true
                    }
                    Match::Rest(order_type) => {
                        waiting.order.order_type = order_type;
                        !one_shot
                    }
                }
            }
        };
        if keep {
            out.push(ExecutionEvent::Accepted {
                client_order_id: id,
                venue_order_id: waiting.venue_order_id.clone(),
            });
            self.waiting.push(WaitingOrder {
                first_day,
                ..waiting
            });
        } else {
            out.push(ExecutionEvent::Cancelled {
                client_order_id: id,
            });
        }
        Ok(())
    }

    /// Check again at the real price, slippage and spread included. The first check could only use
    /// the last price or the order's own.
    fn check_executable(
        &mut self,
        waiting: &WaitingOrder,
        price: Price,
        qty: Qty,
        working: Decimal,
        now_ns: i64,
    ) -> Result<(), RiskRejectReason> {
        let order = &waiting.order;
        match order.order_type {
            OrderType::Stop { .. } => self.gate.check_order_with_working(
                &as_market(order, qty),
                Some(price),
                Decimal::ONE,
                waiting.currency,
                &self.ledger,
                &self.last_prices,
                order.side.sign() * working,
                order.side.sign() * working,
                now_ns,
            ),
            _ => {
                let notional = qty
                    .as_decimal()
                    .checked_mul(price.as_decimal())
                    .ok_or_else(|| RiskRejectReason::InvalidOrder("notional overflow".into()))?;
                self.gate.check_notional(
                    &self.ledger,
                    &order.instrument,
                    order.side.sign() * order.qty.as_decimal(),
                    order.side.sign() * working,
                    notional,
                )
            }
        }
    }

    fn amend(
        &mut self,
        index: usize,
        intent: &OrderIntent,
        now_ns: i64,
        out: &mut Vec<ExecutionEvent>,
    ) -> Result<(), EngineError> {
        let OrderIntent::Amend {
            instrument,
            new_qty,
            new_limit,
            ..
        } = intent
        else {
            return Ok(());
        };
        let WaitingOrder {
            order: mut amended,
            currency,
            ..
        } = self.waiting[index].clone();
        let id = amended.client_order_id.clone();
        if amended.instrument != *instrument {
            let existing = &amended.instrument;
            let reason =
                format!("amend instrument mismatch: existing {existing}, requested {instrument}");
            self.reject(&id, &reason, out);
            return Ok(());
        }
        let working = self.working_qty(instrument, amended.side, Some(index))?;
        let sign = amended.side.sign();
        let signed = sign * new_qty.unwrap_or(amended.qty).as_decimal();
        if !only_reduces(&self.ledger, instrument, signed, sign * working)
            && let Some(unpriced) = self.unpriced_holding(currency)
        {
            return Err(unpriced);
        }
        let checked = self.gate.check_amend(
            intent,
            amended.side,
            amended.qty,
            amended.order_type,
            self.last_prices.get(instrument).copied(),
            Decimal::ONE,
            currency,
            &self.ledger,
            &self.last_prices,
            amended.side.sign() * working,
            now_ns,
        );
        amended.qty = new_qty.unwrap_or(amended.qty);
        amended.order_type = effective_amend_order_type(amended.order_type, *new_limit);
        if let Err(reason) =
            checked.and_then(|()| self.check_working_weight(&amended, working, currency))
        {
            self.refuse_new(&amended, working, Some(index), &reason, out);
            return Ok(());
        }
        let priced = self.last_prices.contains_key(instrument);
        let limits_checked = priced
            && !only_reduces(
                &self.ledger,
                instrument,
                amended.side.sign() * amended.qty.as_decimal(),
                amended.side.sign() * working,
            );
        let closes_only = self.closes_only(&amended);
        let waiting = &mut self.waiting[index];
        waiting.order = amended;
        waiting.closes_only = closes_only;
        waiting.limits_checked = limits_checked;
        // The new terms did not exist before now, so an earlier price cannot fill them.
        waiting.eligible_ns = waiting.eligible_ns.max(now_ns);
        // Neither can the one it got already. What was traded since stays counted.
        if let Some(size) = &mut waiting.cost_model.size {
            size.priced = None;
        }
        out.push(ExecutionEvent::Accepted {
            client_order_id: id,
            venue_order_id: waiting.venue_order_id.clone(),
        });
        Ok(())
    }

    fn held(&self, instrument: &InstrumentId) -> Decimal {
        self.ledger
            .position(instrument)
            .map_or(Decimal::ZERO, |p| p.net_qty())
    }

    /// Whether `order` is accepted as an exit, whatever else waits to close the same position.
    fn closes_only(&self, order: &OpenOrder) -> bool {
        let qty = order.side.sign() * order.qty.as_decimal();
        (order.side == Side::Sell && !self.allow_short)
            || (order.side == Side::Buy && self.short.is_some())
            || only_reduces(&self.ledger, &order.instrument, qty, Decimal::ZERO)
    }

    /// Open quantity on one side of an instrument. Only one side is counted, because a waiting buy
    /// may never fill and so must not hide a waiting sell.
    fn working_qty(
        &self,
        instrument: &InstrumentId,
        side: Side,
        exclude: Option<usize>,
    ) -> Result<Decimal, EngineError> {
        let others = self.waiting.iter().enumerate().filter(|(i, w)| {
            Some(*i) != exclude && w.order.side == side && w.order.instrument == *instrument
        });
        total_qty(others.map(|(_, w)| w))
    }

    /// Whether a sell is larger than what is held plus what waiting market orders are about to buy.
    /// The check is repeated when a waiting sell fills.
    fn opens_short(&self, order: &OpenOrder) -> Result<bool, EngineError> {
        if order.side == Side::Buy {
            return Ok(false);
        }
        let arriving = total_qty(self.waiting.iter().filter(|w| {
            w.order.side == Side::Buy
                && w.order.instrument == order.instrument
                && matches!(w.order.order_type, OrderType::Market)
        }))?;
        let available = self
            .held(&order.instrument)
            .checked_add(arriving)
            .ok_or(EngineError::Overflow("position quantity"))?;
        Ok(available < order.qty.as_decimal())
    }

    /// Whether a holding in `currency` has no price only until it is known whether it was split.
    fn waits_for_split(&self, currency: Currency) -> bool {
        self.in_doubt.iter().any(|id| {
            let position = self.ledger.position(id);
            position.is_some_and(|p| p.currency == currency && !p.net_qty().is_zero())
        })
    }

    /// A position in `currency` that has no price, so that equity is unknown.
    fn unpriced_holding(&self, currency: Currency) -> Option<EngineError> {
        self.ledger
            .positions
            .values()
            .find(|p| {
                p.currency == currency
                    && !p.net_qty().is_zero()
                    && !self.last_prices.contains_key(&p.instrument)
            })
            .map(EngineError::unpriced)
    }

    /// Position limit with the other `working` orders on the same side filled, valued at the
    /// price the order is expected to get.
    fn check_working_weight(
        &self,
        order: &OpenOrder,
        working: Decimal,
        currency: Currency,
    ) -> Result<(), RiskRejectReason> {
        let last = self.last_prices.get(&order.instrument).copied();
        let price = expected_price(order.order_type, order.side, last);
        let Some(price) = price.filter(|_| !working.is_zero()) else {
            return Ok(());
        };
        let invalid = |what: &str| RiskRejectReason::InvalidOrder(what.to_string());
        let held = self.held(&order.instrument);
        let projected = working
            .checked_add(order.qty.as_decimal())
            .and_then(|adding| held.checked_add(order.side.sign() * adding))
            .ok_or_else(|| invalid("position quantity overflow"))?;
        if projected.abs() <= held.abs() {
            return Ok(());
        }
        let mut marks = self.last_prices.clone();
        marks.entry(order.instrument.clone()).or_insert(price);
        let equity = self
            .ledger
            .equity(currency, &marks)
            .map_err(|e| invalid(&e.to_string()))?;
        let limit_pct = self.gate.limits().max_position_weight_pct;
        let projected_weight_pct = if equity > Decimal::ZERO {
            projected
                .abs()
                .checked_mul(price.as_decimal())
                .and_then(|v| v.checked_mul(dec!(100)))
                .and_then(|v| v.checked_div(equity))
                .ok_or_else(|| invalid("weight calculation overflow"))?
        } else {
            dec!(100)
        };
        if equity <= Decimal::ZERO || projected_weight_pct > limit_pct {
            return Err(RiskRejectReason::PositionWeightExceeded {
                projected_weight_pct,
                limit_pct,
            });
        }
        Ok(())
    }

    /// Refuse a new or amended order. When it would have been an exit but for the orders already
    /// waiting on its side, name the first of them, because it may be a forgotten one.
    fn refuse_new(
        &mut self,
        order: &OpenOrder,
        working: Decimal,
        exclude: Option<usize>,
        reason: &RiskRejectReason,
        out: &mut Vec<ExecutionEvent>,
    ) {
        let sign = order.side.sign();
        let reduces = |working: Decimal| {
            let qty = sign * order.qty.as_decimal();
            only_reduces(&self.ledger, &order.instrument, qty, sign * working)
        };
        let covering = self.waiting.iter().enumerate().find(|(i, w)| {
            Some(*i) != exclude
                && w.order.side == order.side
                && w.order.instrument == order.instrument
        });
        let text = match covering {
            Some((_, w)) if reduces(Decimal::ZERO) && !reduces(working) => format!(
                "{reason}; waiting order {} already covers this position, so cancel it first",
                w.order.client_order_id
            ),
            _ => reason.to_string(),
        };
        self.count_rejection(&order.client_order_id, text, reason.rule(), out);
    }

    fn refuse(&mut self, id: &str, reason: &RiskRejectReason, out: &mut Vec<ExecutionEvent>) {
        self.count_rejection(id, reason.to_string(), reason.rule(), out);
    }

    fn reject(&mut self, id: &str, reason: &str, out: &mut Vec<ExecutionEvent>) {
        self.count_rejection(id, reason.to_string(), reason.to_string(), out);
    }

    fn count_rejection(
        &mut self,
        id: &str,
        reason: String,
        rule: String,
        out: &mut Vec<ExecutionEvent>,
    ) {
        *self.rejections.entry(rule).or_default() += 1;
        out.push(ExecutionEvent::Rejected {
            client_order_id: id.to_string(),
            reason,
        });
    }
}

/// The strategy that sent an order of `run`, which is stored as `run-<time>-<strategy>-<number>`, or with `-stop`
/// before the number.
fn strategy_of(id: &str) -> &str {
    let sent = id
        .strip_prefix("run-")
        .and_then(|rest| rest.split_once('-'));
    let sent = sent.map_or(id, |(_, sent)| sent);
    let name = sent.rsplit_once('-').map_or(sent, |(name, _)| name);
    name.strip_suffix("-stop").unwrap_or(name)
}

/// Names the period of `event` whose volume limits an order.
fn volume_key(by: LimitedBy, event: &MarketEvent) -> i64 {
    period_of(by, event.instrument(), first_price_ts_ns(event))
}

/// Names the period whose volume limits an order that gets a price of `ts_ns`.
fn period_of(by: LimitedBy, instrument: &InstrumentId, ts_ns: i64) -> i64 {
    match by {
        LimitedBy::Day => session_day(instrument, ts_ns),
        LimitedBy::Bar => ts_ns,
        LimitedBy::Week => week_start(instrument, session_day(instrument, ts_ns)),
        LimitedBy::Part(minutes) => {
            let hours = Hours::of(instrument);
            let part = hours.and_then(|hours| hours.part(ts_ns, i64::from(minutes) * MINUTE_NS));
            // What is outside of the session belongs to no bar.
            part.map_or(ts_ns, |(open, _)| open)
        }
    }
}

/// What a bar says about the volume that limits an order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Says {
    /// All of it, so the bar settles the order.
    All,
    /// A part of it.
    Some,
    /// Nothing: it is the bar of a strategy on another size. The minutes and the bar of its own size count.
    Nothing,
}

/// What `bar` says to an order that is limited `by` the volume of its own period. `whole` is that of
/// [`NewPrice::whole`].
fn says(by: LimitedBy, bar: &Bar, whole: Option<LimitedBy>) -> Says {
    let span_ns = bar.close_ts_ns.saturating_sub(bar.open_ts_ns);
    if span_ns <= MINUTE_NS {
        return if by == LimitedBy::Bar {
            Says::All
        } else {
            Says::Some
        };
    }
    if let Some(whole) = whole {
        return if whole == by {
            Says::All
        } else {
            Says::Nothing
        };
    }
    // Nobody said which bar it is: a day that stands in for minutes that no source has any more.
    match by {
        LimitedBy::Bar => Says::All,
        LimitedBy::Day if !is_long(bar) => Says::All,
        LimitedBy::Week if is_long(bar) => Says::All,
        LimitedBy::Week => Says::Some,
        LimitedBy::Day | LimitedBy::Part(_) => Says::Nothing,
    }
}

/// Whether a session ends with the bar that ends at `end_ns`.
fn is_last_part(instrument: &InstrumentId, end_ns: i64) -> bool {
    let next_ns = end_ns.saturating_add(1);
    Hours::of(instrument).is_some_and(|hours| hours.part(next_ns, MINUTE_NS).is_none())
}

/// Which moment's cash pays for a fill at `filled_ns`: an order that could have traded at the open has the
/// cash of that moment.
fn paid_at(opened_ns: Option<i64>, order: &WaitingOrder, filled_ns: i64) -> i64 {
    opened_ns
        .filter(|_| order.is_one_shot())
        .map_or(filled_ns, |ns| ns.max(order.eligible_ns).min(filled_ns))
}

fn first_and_last(event: &MarketEvent) -> [Option<Price>; 2] {
    match event {
        MarketEvent::Bar(bar) => [Some(bar.open), Some(bar.close)],
        MarketEvent::Tick(tick) => [Some(tick.last); 2],
        MarketEvent::BookSnapshot(book) => [book.mid().and_then(|mid| Price::try_new(mid).ok()); 2],
    }
}

fn total_qty<'a>(
    mut orders: impl Iterator<Item = &'a WaitingOrder>,
) -> Result<Decimal, EngineError> {
    orders
        .try_fold(Decimal::ZERO, |sum, w| {
            sum.checked_add(w.order.qty.as_decimal())
        })
        .ok_or(EngineError::Overflow("waiting order quantity"))
}

/// What an order whose price was reached is from then on: a stop-limit does not trigger twice.
const fn once_triggered(order_type: OrderType) -> OrderType {
    match order_type {
        OrderType::StopLimit { limit, .. } => OrderType::Limit { price: limit },
        other => other,
    }
}

/// What an order is for the rest that the volume left, once its price was reached.
const fn once_reached(order_type: OrderType) -> OrderType {
    match order_type {
        OrderType::Stop { .. } => OrderType::Market,
        other => once_triggered(other),
    }
}

/// Leave that much less of the volume of `event` to the `others` of the same share as `filled` took.
fn take_volume<'a>(
    filled: &[ExecutionEvent],
    event: &MarketEvent,
    others: impl Iterator<Item = &'a mut WaitingOrder>,
) {
    let fills = || {
        filled.iter().filter_map(|event| match event {
            ExecutionEvent::Filled(fill) => Some(fill),
            _ => None,
        })
    };
    for other in others {
        let Some(of) = other.limited_by().map(|by| volume_key(by, event)) else {
            continue;
        };
        for fill in fills().filter(|fill| fill.instrument == other.order.instrument) {
            if let Some(size) = &mut other.cost_model.size {
                size.take(of, fill.fill_qty.as_decimal());
            }
        }
    }
}

/// The order as a market order for `qty`, to check a fill at its real price.
fn as_market(order: &OpenOrder, qty: Qty) -> OrderIntent {
    OrderIntent::Submit {
        client_order_id: order.client_order_id.clone(),
        instrument: order.instrument.clone(),
        side: order.side,
        qty,
        order_type: OrderType::Market,
        tif: order.tif,
    }
}

impl Broker for SimBroker {
    fn on_market(
        &mut self,
        event: &MarketEvent,
        now_ns: i64,
    ) -> Result<Vec<ExecutionEvent>, EngineError> {
        self.close_begun(event)?;
        let closed = self.closed.iter().position(|i| i == event.instrument());
        if let Some(n) = closed {
            // The strategy hears of all the fills before it sees the first of these bars.
            self.closed.swap_remove(n);
            self.current = Some(event.clone());
            return Ok(std::mem::take(&mut self.untold));
        }
        // What the account can no longer cover is bought back first, at this open.
        let mut executions = Vec::new();
        self.cover_when_due(event, &mut executions);
        // As with bars that begin together: what is held over the close before counts first, then the orders
        // meet the open, and then comes what falls due later in the bar.
        self.pay_dividends(event, now_ns)?;
        let mut shown = Shown::new(event.clone(), now_ns);
        self.open(std::slice::from_mut(&mut shown));
        self.pay_within(event)?;
        self.close(&mut shown);
        self.current = Some(shown.seen);
        executions.append(&mut shown.executions);
        Ok(executions)
    }

    fn submit(
        &mut self,
        intent: &OrderIntent,
        now_ns: i64,
    ) -> Result<Vec<ExecutionEvent>, EngineError> {
        Self::submit(self, intent, now_ns)
    }

    fn ledger(&self) -> &PortfolioLedger {
        if self.stopped.is_some_and(|limit| limit.basket) {
            return &self.no_money;
        }
        &self.ledger
    }

    fn last_prices(&self) -> &BTreeMap<InstrumentId, Price> {
        &self.last_prices
    }

    fn waiting_orders(&self) -> Result<Vec<OpenOrder>, EngineError> {
        Ok(self.open_orders())
    }
}
