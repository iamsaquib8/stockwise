//! Dividends in a backtest: who gets them, when, and what they add to a result.
//!
//! A position held over the last close before the ex-date gets quantity x amount as cash with the
//! first price of the ex-date, before any order meets that price. So a buy at the ex-date's open
//! gets nothing, a sell at that open keeps the dividend, and the cash arrives together with the
//! price drop it explains. That is not lookahead: the quantity was fixed by the close before, and
//! the ex-date and amount are announced ahead of it. The real payment comes days or weeks later.
//! A short position pays. Tax is not taken off, and nothing is reinvested.
//!
//! A weekly bar can have the ex-date inside. Then its close brings the cash, for what was held since its
//! open.
//!
//! Paper trading does not count dividends.

use crate::benchmark::display_money;
use crate::calendar::{LONGEST_INTRADAY_BAR_NS, is_long};
use crate::error::EngineError;
use crate::fill::first_price_ts_ns;
use crate::ledger::PortfolioLedger;
use crate::today::utc_day_index;
use rust_decimal::Decimal;
use rust_decimal::prelude::{Signed, ToPrimitive};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use stockwise_types::{Currency, Dividend, Fill, InstrumentId, MarketEvent, Money};

/// The dividends a backtest counts. The default counts none.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DividendSet {
    /// Whether dividends are part of the test.
    pub counted: bool,
    /// Every known dividend of the symbols, in any order.
    pub dividends: Vec<Dividend>,
    /// Symbols whose dividends are not known for all of the dates.
    pub missing: Vec<InstrumentId>,
}

impl DividendSet {
    /// An empty set to [`Self::add`] symbols to.
    #[must_use]
    pub fn new(counted: bool) -> Self {
        Self {
            counted,
            ..Self::default()
        }
    }

    /// Add what is known of one symbol; `complete` when that covers all of the dates.
    pub fn add(&mut self, id: &InstrumentId, dividends: Vec<Dividend>, complete: bool) {
        self.dividends.extend(dividends);
        if !complete {
            self.missing.push(id.clone());
        }
    }

    /// Whether every symbol's dividends are counted, so that the result is a total return.
    #[must_use]
    pub fn is_total_return(&self) -> bool {
        self.counted && self.missing.is_empty()
    }

    /// The dividends to pay out: none when they are not counted.
    #[must_use]
    pub(crate) fn payable(&self) -> &[Dividend] {
        if self.counted { &self.dividends } else { &[] }
    }
}

/// Dividends that have not been reached yet, per instrument.
#[derive(Debug, Clone, Default)]
pub(crate) struct DividendBook(BTreeMap<InstrumentId, VecDeque<Dividend>>);

impl DividendBook {
    pub(crate) fn new(dividends: &[Dividend]) -> Self {
        let mut sorted = dividends.to_vec();
        sorted.sort_by_key(|d| d.ex_ns);
        let mut book = Self::default();
        for dividend in sorted {
            book.0
                .entry(dividend.instrument.clone())
                .or_default()
                .push_back(dividend);
        }
        book
    }

    /// Take out the dividends whose ex-date `event` has reached, so each one is seen once. Those
    /// from before the first event come out too, when nothing is held yet.
    pub(crate) fn take_due(&mut self, event: &MarketEvent) -> Vec<Dividend> {
        let mut due = Vec::new();
        if let Some(waiting) = self.0.get_mut(event.instrument()) {
            while waiting.front().is_some_and(|d| reached(d.ex_ns, event)) {
                due.extend(waiting.pop_front());
            }
        }
        due
    }

    /// Take out the dividends whose ex-date is inside `event`, a bar of several days. Whoever held the
    /// share since the open of that bar gets them, and they are there with its close, which has their
    /// price drop in it.
    pub(crate) fn take_within(&mut self, event: &MarketEvent) -> Vec<Dividend> {
        let mut due = Vec::new();
        if let MarketEvent::Bar(bar) = event
            && is_long(bar)
            && let Some(waiting) = self.0.get_mut(&bar.instrument)
        {
            while waiting.front().is_some_and(|d| d.ex_ns <= bar.close_ts_ns) {
                due.extend(waiting.pop_front());
            }
        }
        due
    }
}

/// Whether the first price of `event` is one without the dividend.
fn reached(ex_ns: i64, event: &MarketEvent) -> bool {
    let first = first_price_ts_ns(event);
    // Sources stamp a daily bar at midnight or at the open, so daily bars go by the day.
    let same_day = matches!(event, MarketEvent::Bar(bar)
        if bar.close_ts_ns - bar.open_ts_ns > LONGEST_INTRADAY_BAR_NS
            && utc_day_index(first) >= utc_day_index(ex_ns));
    first >= ex_ns || same_day
}

/// One dividend booked in a backtest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DividendPayment {
    /// The share that paid.
    pub instrument: InstrumentId,
    /// When it was booked: the first price of the ex-date, in UTC nanoseconds. Inside a weekly bar it is
    /// the ex-date.
    pub ts_ns: i64,
    /// Units held over the close before, negative for a short position.
    pub qty: Decimal,
    /// Cash per unit.
    pub amount: Decimal,
    /// Cash added to the account, negative for a short position.
    pub cash: Decimal,
    /// How many of the result's fills came before it.
    pub fills_before: usize,
}

fn cash_for(qty: Decimal, amount: Decimal) -> Result<Decimal, EngineError> {
    qty.checked_mul(amount)
        .ok_or(EngineError::Overflow("dividend"))
}

pub(crate) fn add(sum: Decimal, cash: Decimal) -> Result<Decimal, EngineError> {
    sum.checked_add(cash)
        .ok_or(EngineError::Overflow("dividend sum"))
}

/// Total cash of `payments`.
pub(crate) fn total(payments: &[DividendPayment]) -> Result<Decimal, EngineError> {
    payments
        .iter()
        .try_fold(Decimal::ZERO, |sum, p| add(sum, p.cash))
}

/// Cash for `qty` units from every dividend in `due`.
pub(crate) fn cash_from(due: &[Dividend], qty: Decimal) -> Result<Decimal, EngineError> {
    due.iter()
        .try_fold(Decimal::ZERO, |sum, d| add(sum, cash_for(qty, d.amount)?))
}

/// Book `dividend` for what `ledger` holds of it. `None` when it holds nothing.
///
/// It counts towards the day's profit or loss, where it offsets the drop of the price.
pub(crate) fn pay(
    ledger: &mut PortfolioLedger,
    dividend: &Dividend,
    ts_ns: i64,
) -> Result<Option<DividendPayment>, EngineError> {
    let Some(position) = ledger.position(&dividend.instrument) else {
        return Ok(None);
    };
    let (qty, currency) = (position.net_qty(), position.currency);
    if qty.is_zero() {
        return Ok(None);
    }
    let cash = cash_for(qty, dividend.amount)?;
    ledger.pay_dividend(&dividend.instrument, Money::new(cash, currency))?;
    Ok(Some(DividendPayment {
        instrument: dividend.instrument.clone(),
        ts_ns,
        qty,
        amount: dividend.amount,
        cash,
        fills_before: ledger.fills.len(),
    }))
}

/// What each fill realised: `None` for one that only opens or adds to a position, otherwise the
/// profit or loss after the fees of both sides, with the dividends of the units it closed.
///
/// Units are closed first in, first out, and take the dividends paid while they were held along.
/// Dividends of units still held at the end belong to no closed trade.
pub fn closed_results(
    fills: &[Fill],
    payments: &[DividendPayment],
    currency: Currency,
) -> Result<Vec<Option<Decimal>>, EngineError> {
    let mut book = PortfolioLedger::new();
    // Units and dividends so far of each open lot, oldest first.
    let mut lots: BTreeMap<&InstrumentId, VecDeque<(Decimal, Decimal)>> = BTreeMap::new();
    let mut payments = payments.iter().peekable();
    let mut out = Vec::with_capacity(fills.len());
    for (i, fill) in fills.iter().enumerate() {
        while let Some(paid) = payments.next_if(|p| p.fills_before <= i) {
            for (qty, dividends) in lots.entry(&paid.instrument).or_default() {
                let cash = cash_for(*qty * paid.qty.signum(), paid.amount)?;
                *dividends = add(*dividends, cash)?;
            }
        }
        let held = book
            .position(&fill.instrument)
            .map_or(Decimal::ZERO, |p| p.net_qty());
        let mut realized = book.apply_fill(fill, currency, Decimal::ONE)?;
        let open = lots.entry(&fill.instrument).or_default();
        let mut left = fill.fill_qty.as_decimal();
        let closes = held * fill.side.sign() < Decimal::ZERO;
        while closes && left > Decimal::ZERO {
            let Some((qty, dividends)) = open.front_mut() else {
                break;
            };
            if *qty <= left {
                realized = add(realized, *dividends)?;
                left -= *qty;
                open.pop_front();
            } else {
                let share = cash_for(*dividends, left)? / *qty;
                realized = add(realized, share)?;
                *dividends -= share;
                *qty -= left;
                left = Decimal::ZERO;
            }
        }
        if left > Decimal::ZERO {
            open.push_back((left, Decimal::ZERO));
        }
        out.push(closes.then_some(realized));
    }
    Ok(out)
}

/// What dividends did to a backtest.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DividendSummary {
    /// Whether dividends are part of the returns.
    pub counted: bool,
    /// Cash the strategy got, less what short positions paid.
    pub received: Decimal,
    /// That cash as a percentage of the starting cash: its direct part of the return.
    pub return_pct: f64,
    /// Cash that buy and hold got.
    pub buy_and_hold_received: Decimal,
    /// Symbols whose dividends are not known for all of the dates.
    pub missing: Vec<InstrumentId>,
    /// The same in one or two sentences.
    pub note: String,
}

pub(crate) fn summarize(
    set: &DividendSet,
    received: Decimal,
    held: Decimal,
    initial_cash: Money,
    short: bool,
) -> DividendSummary {
    let return_pct = received
        .checked_div(initial_cash.amount)
        .and_then(|r| r.checked_mul(Decimal::ONE_HUNDRED))
        .and_then(|r| r.to_f64())
        .unwrap_or(0.0);
    let money = |d| display_money(d, initial_cash.currency);
    let mut note = if !set.counted {
        "Not counted: they were switched off, so holding shares is understated.".to_string()
    } else if !received.is_zero() || !held.is_zero() {
        let (what, amount) = if received < Decimal::ZERO {
            ("paid to the lenders of the shares", received.abs())
        } else {
            ("received before tax", received)
        };
        format!(
            "{} {what}, {return_pct:.2} points of the return. Buy and hold received {}.",
            money(amount),
            money(held)
        )
    } else if set.dividends.is_empty() && !set.missing.is_empty() {
        "None counted.".into()
    } else {
        "None fell due while shares were held.".into()
    };
    if set.counted && !set.missing.is_empty() {
        let names: Vec<String> = set
            .missing
            .iter()
            .map(|id| id.to_string().trim_start_matches("AUTO:").to_string())
            .collect();
        note.push_str(&format!(
            " Dividends of {} are not available for all of these dates, so the returns can be {}.",
            names.join(", "),
            // The owner gets them, and who sold short pays them.
            if short { "overstated" } else { "understated" }
        ));
    }
    DividendSummary {
        counted: set.counted,
        received,
        return_pct,
        buy_and_hold_received: held,
        missing: if set.counted {
            set.missing.clone()
        } else {
            Vec::new()
        },
        note,
    }
}
