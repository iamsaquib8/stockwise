//! What dated trades earned after charges, next to the same money in an index fund on the same days.
//!
//! Two kinds of numbers must not meet. A trade has the price and the quantity of its day. A price history is
//! restated after every split, so its old prices are for shares of today. Money that moved is counted from the
//! trade alone. Everything that needs a price from the history first turns the traded shares into shares of today.
//!
//! What is missing is named, never guessed: a share that cannot be measured is left out with all its trades.

use crate::error::EngineError;
use crate::money_weighted::{CashFlow, Yearly, yearly};
use crate::verdict::{Judged, judge};
use chrono::{Datelike, Months, NaiveDate};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};
use rust_decimal_macros::dec;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use stockwise_types::{InstrumentId, Side};

/// What a trade cost besides its price.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Charge {
    Known(Decimal),
    /// Worked out from a list of charges, not read from the broker.
    Estimated(Decimal),
    /// Counted as nothing, and said so.
    Unknown,
}

/// A buy or a sell, with the quantity and the money of its day.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatedTrade {
    pub instrument: InstrumentId,
    pub day: NaiveDate,
    pub side: Side,
    pub qty: Decimal,
    /// Money of the whole trade, before charges.
    pub value: Decimal,
    pub charge: Charge,
}

/// A share that is not in the sum, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LeftOut {
    pub share: String,
    pub why: String,
}

/// A split or a bonus issue: `new` shares for `old` ones from `day` on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShareSplit {
    pub day: NaiveDate,
    /// `None` when the source does not say it.
    pub ratio: Option<(i64, i64)>,
}

/// One day of a price history, in shares of today.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DayPrice {
    pub low: Decimal,
    pub high: Decimal,
    pub close: Decimal,
}

/// What is known of a share or a fund.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShareHistory {
    pub prices: BTreeMap<NaiveDate, DayPrice>,
    /// Ex-date and cash for one share of today.
    pub dividends: Vec<(NaiveDate, Decimal)>,
    pub splits: Vec<ShareSplit>,
}

/// Cash that a share paid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Received {
    pub instrument: InstrumentId,
    pub ex_day: NaiveDate,
    pub cash: Decimal,
}

/// One share in the sum.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShareResult {
    pub instrument: InstrumentId,
    /// Shares held at the end, as they were counted then.
    pub qty: Decimal,
    pub paid_in: Decimal,
    pub taken_out: Decimal,
    pub dividends: Decimal,
    pub value: Decimal,
    pub profit: Decimal,
}

/// The same money in the index fund.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct IndexResult {
    pub value: Decimal,
    pub profit: Decimal,
    pub yearly: Yearly,
    /// The first day on which more was taken out than the fund was worth. From then on the fund is in debt: what was
    /// taken out beyond its worth moves with its price, so that both still get the same money.
    pub ran_out: Option<NaiveDate>,
}

/// The shares and the same money in the index fund at the end of one day.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DayValue {
    pub day: NaiveDate,
    pub value: Decimal,
    /// `None` without a fund, or without its price.
    pub index: Option<Decimal>,
    /// What one rupee that was in from the first day became. Money that is put in or taken out does not change it.
    pub growth: f64,
    /// The same in the fund, for the same money at the same times.
    pub index_growth: Option<f64>,
}

/// What [`measure_daily`] adds to [`Returns`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Daily {
    pub days: Vec<DayValue>,
    /// What the money of each share earned in the fund. All of them add up to the profit of the fund.
    pub in_index: BTreeMap<InstrumentId, Decimal>,
}

/// What happened in the calendar month of the last day.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MonthResult {
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub profit: Decimal,
    /// Of the money that was in at each time; 0.01 is 1%.
    pub change: f64,
    /// The change of the index. `None` without one.
    pub index: Option<f64>,
}

/// What the trades came to on one day.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Returns {
    pub first_day: Option<NaiveDate>,
    /// The first day asked for with `--from`, when a period was chosen.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub period_from: Option<NaiveDate>,
    /// Value of shares held at the start of `period_from`, at the closing price of the trading day before.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opening_value: Option<Decimal>,
    /// Day of the newest closing price behind `opening_value`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opening_priced_on: Option<NaiveDate>,
    /// Day of the prices behind `value`. `None` when nothing is held.
    pub priced_on: Option<NaiveDate>,
    pub as_of: NaiveDate,
    /// Buys with their charges.
    pub paid_in: Decimal,
    /// Sells after their charges.
    pub taken_out: Decimal,
    /// Before tax.
    pub dividends: Decimal,
    pub value: Decimal,
    /// `value + taken_out + dividends - paid_in`.
    pub profit: Decimal,
    pub charges: Decimal,
    pub trades: usize,
    pub charges_estimated: usize,
    pub charges_unknown: usize,
    pub yearly: Yearly,
    pub index: Option<IndexResult>,
    /// The money of a strategy, from [`measure_set_aside`].
    pub set_aside: Option<Decimal>,
    /// `None` when nothing was invested in that month, or a price is missing.
    pub month: Option<MonthResult>,
    /// Better or worse than the index in each whole month; 0.01 is one point.
    pub months: Vec<f64>,
    pub verdict: Judged,
    pub shares: Vec<ShareResult>,
    pub received: Vec<Received>,
    /// Shares that could not be measured, and why.
    pub left_out: Vec<LeftOut>,
    pub notes: Vec<String>,
}

impl Returns {
    /// Whether there were trades and none of them could be measured. Then a zero would be wrong.
    #[must_use]
    pub fn is_unknown(&self) -> bool {
        self.shares.is_empty() && !self.left_out.is_empty()
    }

    /// Profit as a percent of the money put in, rounded to one decimal place.
    /// `None` when nothing was put in or when the result is unknown.
    #[must_use]
    pub fn gain_percent(&self) -> Option<Decimal> {
        if self.is_unknown() || self.paid_in <= Decimal::ZERO {
            return None;
        }
        percent_of(self.profit, self.paid_in)
    }

    /// Index fund profit as a percent of the money put in, rounded to one decimal place.
    /// `None` when there is no index result or nothing was put in.
    #[must_use]
    pub fn index_gain_percent(&self) -> Option<Decimal> {
        let index = self.index.as_ref()?;
        if self.paid_in <= Decimal::ZERO {
            return None;
        }
        percent_of(index.profit, self.paid_in)
    }
}

fn percent_of(profit: Decimal, paid_in: Decimal) -> Option<Decimal> {
    let rounded = profit
        .checked_mul(Decimal::ONE_HUNDRED)?
        .checked_div(paid_in)?
        .round_dp_with_strategy(1, RoundingStrategy::MidpointAwayFromZero);
    Some(if rounded.is_zero() {
        Decimal::ZERO
    } else {
        rounded
    })
}

/// How old a price may be, for days on which the market was closed or the share did not trade.
const OLDEST_PRICE_DAYS: i64 = 10;

/// Take out days whose close is far from the days around it, such as one with a price in another unit. Returns
/// them. A price that stays at its new level, as after a crash, is not one. The first and the last days have
/// fewer days around them, so only a price that is several times too high or too low counts there.
pub fn drop_odd_days(history: &mut ShareHistory) -> Vec<NaiveDate> {
    const AROUND: usize = 3;
    const INSIDE: (Decimal, Decimal) = (dec!(0.6), dec!(1.6));
    const AT_THE_ENDS: (Decimal, Decimal) = (dec!(0.2), dec!(5));
    let closes: Vec<(NaiveDate, Decimal)> =
        history.prices.iter().map(|(d, p)| (*d, p.close)).collect();
    let odd: Vec<NaiveDate> = (0..closes.len())
        .filter_map(|i| {
            let (from, to) = (i.saturating_sub(AROUND), (i + AROUND + 1).min(closes.len()));
            let whole = to - from == 2 * AROUND + 1;
            let mut others: Vec<Decimal> = closes[from..to].iter().map(|c| c.1).collect();
            if others.len() <= AROUND {
                return None;
            }
            if !whole {
                others.remove(i - from);
            }
            others.sort_unstable();
            let ratio = closes[i].1.checked_div(others[others.len() / 2])?;
            let (low, high) = if whole { INSIDE } else { AT_THE_ENDS };
            (ratio < low || ratio > high).then_some(closes[i].0)
        })
        .collect();
    history.prices.retain(|day, _| !odd.contains(day));
    odd
}

fn overflow() -> EngineError {
    EngineError::Overflow("returns")
}

fn times(a: Decimal, b: Decimal) -> Result<Decimal, EngineError> {
    a.checked_mul(b).ok_or_else(overflow)
}

fn plus(a: Decimal, b: Decimal) -> Result<Decimal, EngineError> {
    a.checked_add(b).ok_or_else(overflow)
}

impl ShareHistory {
    /// The last close up to `day`, and its day.
    fn close_at(&self, day: NaiveDate) -> Option<(NaiveDate, Decimal)> {
        let (on, price) = self.prices.range(..=day).next_back()?;
        ((day - *on).num_days() <= OLDEST_PRICE_DAYS).then_some((*on, price.close))
    }

    /// `qty` shares of `day` in shares of today. Splits without a ratio count as none.
    pub fn in_todays_shares(&self, qty: Decimal, day: NaiveDate) -> Result<Decimal, EngineError> {
        let (new, old) = self.ratio_after(day)?;
        times(qty, new)?.checked_div(old).ok_or_else(overflow)
    }

    /// The other way round.
    fn in_shares_of(&self, qty: Decimal, day: NaiveDate) -> Result<Decimal, EngineError> {
        let (new, old) = self.ratio_after(day)?;
        Ok(times(qty, old)?
            .checked_div(new)
            .ok_or_else(overflow)?
            .round_dp(8)
            .normalize())
    }

    fn ratio_after(&self, day: NaiveDate) -> Result<(Decimal, Decimal), EngineError> {
        let ratios = self.splits.iter().filter(|s| s.day > day);
        ratios
            .filter_map(|s| s.ratio)
            .try_fold((Decimal::ONE, Decimal::ONE), |(new, old), (n, o)| {
                Ok((times(new, n.into())?, times(old, o.into())?))
            })
    }
}

/// The trades of one share that could be measured.
struct Measured<'a> {
    history: &'a ShareHistory,
    /// Day and change of the number of shares, in shares of today.
    steps: Vec<(NaiveDate, Decimal)>,
    /// Money put in, or taken out when negative.
    flows: Vec<(NaiveDate, Decimal)>,
    result: ShareResult,
    received: Vec<Received>,
    /// Day of the price behind `result.value`, when shares are held.
    priced_on: Option<NaiveDate>,
    /// Value of shares held at the start of a chosen period.
    opening_value: Decimal,
    /// Day of the price behind `opening_value`, when shares were held at the start.
    opening_priced_on: Option<NaiveDate>,
    /// Whether anything was held at the start or traded in the period.
    in_period: bool,
    notes: Vec<String>,
}

impl Measured<'_> {
    fn held(&self, holds: impl Fn(NaiveDate) -> bool) -> Decimal {
        let steps = self.steps.iter().filter(|(day, _)| holds(*day));
        settled(steps.map(|(_, qty)| *qty).sum())
    }

    /// `None` when shares are held and their price is not known.
    fn value_at(&self, day: NaiveDate) -> Option<Decimal> {
        let held = self.held(|d| d <= day);
        if held.is_zero() {
            return Some(Decimal::ZERO);
        }
        held.checked_mul(self.history.close_at(day)?.1)
    }

    /// The stretches of time in which shares were held, and how many.
    fn stretches(&self, as_of: NaiveDate) -> Vec<(NaiveDate, NaiveDate, Decimal)> {
        let days: BTreeSet<NaiveDate> = self.steps.iter().map(|s| s.0).chain([as_of]).collect();
        let days: Vec<NaiveDate> = days.into_iter().collect();
        let held = |pair: &[NaiveDate]| {
            let held = self.held(|d| d <= pair[0]);
            (held > Decimal::ZERO).then_some((pair[0], pair[1], held))
        };
        days.windows(2).filter_map(held).collect()
    }

    /// How long one bought share was held on average, in days.
    fn average_days(&self, as_of: NaiveDate) -> f64 {
        let float = |d: Decimal| d.to_f64().unwrap_or(0.0);
        let bought: Decimal = self.steps.iter().map(|s| s.1.max(Decimal::ZERO)).sum();
        let days = |(from, to, held): &(NaiveDate, NaiveDate, Decimal)| {
            (*to - *from).num_days() as f64 * float(*held)
        };
        let held: f64 = self.stretches(as_of).iter().map(days).sum();
        held / float(bought).max(f64::MIN_POSITIVE)
    }

    /// The largest fall in one day while shares were held, when no split explains it.
    fn sudden_fall(&self, from: Option<NaiveDate>, as_of: NaiveDate) -> Option<String> {
        /// A bonus issue of one share for four takes a fifth off the price.
        const LARGEST: Decimal = dec!(0.8);
        let days: Vec<_> = self.history.prices.range(..=as_of).collect();
        let (day, ratio) = days
            .windows(2)
            .filter_map(|pair| {
                let (day, ratio) = (*pair[1].0, pair[1].1.close.checked_div(pair[0].1.close)?);
                let in_window = from.is_none_or(|f| day >= f);
                let explained = self.history.splits.iter().any(|s| s.day == day);
                (in_window && ratio <= LARGEST && !explained && !self.held(|d| d < day).is_zero())
                    .then_some((day, ratio))
            })
            .min_by_key(|(_, ratio)| *ratio)?;
        let percent = ((Decimal::ONE - ratio) * Decimal::ONE_HUNDRED).round();
        Some(format!(
            "{} fell by {percent}% on {day}. If that was a bonus issue or a demerger, its numbers are wrong.",
            plain_name(&self.result.instrument)
        ))
    }
}

/// Days on which at least one of `shares` was held.
fn days_invested(shares: &[Measured<'_>], as_of: NaiveDate) -> i64 {
    let mut stretches: Vec<_> = shares.iter().flat_map(|s| s.stretches(as_of)).collect();
    stretches.sort_unstable_by_key(|s| (s.0, s.1));
    let mut days = 0;
    let mut until = NaiveDate::MIN;
    for (from, to, _) in stretches {
        let from = from.max(until);
        if to > from {
            days += (to - from).num_days();
            until = to;
        }
    }
    days
}

/// A rest that comes only from dividing by the ratio of a split is nothing.
#[must_use]
pub fn settled(qty: Decimal) -> Decimal {
    if qty.abs() < dec!(0.000001) {
        Decimal::ZERO
    } else {
        qty
    }
}

/// Whether nothing was traded on or after `from` and earlier trades add up to nothing held without ever selling
/// more than was bought before.
#[must_use]
pub fn sold_out_before(
    trades: impl IntoIterator<Item = (NaiveDate, Side, Decimal)>,
    from: NaiveDate,
) -> bool {
    let mut trades: Vec<_> = trades.into_iter().collect();
    trades.sort_by_key(|(day, side, _)| (*day, *side == Side::Sell));
    let mut held = Decimal::ZERO;
    for (day, side, qty) in trades {
        if day >= from {
            return false;
        }
        let next = match side {
            Side::Buy => held.checked_add(qty),
            Side::Sell => held.checked_sub(qty),
        };
        let Some(next) = next else {
            return false;
        };
        held = settled(next);
        if held < Decimal::ZERO {
            return false;
        }
    }
    held.is_zero()
}

/// The trades of one share, or why they cannot be measured. `trades` are in the order of their days.
fn measure_one<'a>(
    id: &InstrumentId,
    trades: &[&DatedTrade],
    history: Option<&'a ShareHistory>,
    from: Option<NaiveDate>,
    as_of: NaiveDate,
) -> Result<Result<Measured<'a>, String>, EngineError> {
    let Some(history) = history.filter(|h| !h.prices.is_empty()) else {
        return Ok(Err("no prices are known".into()));
    };
    let in_period = |day: NaiveDate| from.is_none_or(|f| day >= f);
    let mut one = Measured {
        history,
        steps: Vec::new(),
        flows: Vec::new(),
        result: ShareResult {
            instrument: id.clone(),
            qty: Decimal::ZERO,
            paid_in: Decimal::ZERO,
            taken_out: Decimal::ZERO,
            dividends: Decimal::ZERO,
            value: Decimal::ZERO,
            profit: Decimal::ZERO,
        },
        received: Vec::new(),
        priced_on: None,
        opening_value: Decimal::ZERO,
        opening_priced_on: None,
        in_period: from.is_none(),
        notes: Vec::new(),
    };
    let mut unchecked = BTreeSet::new();
    let mut held = Decimal::ZERO;
    let mut splits: Vec<&ShareSplit> = history.splits.iter().filter(|s| s.day <= as_of).collect();
    splits.sort_unstable_by_key(|s| s.day);
    let mut splits = splits.into_iter().peekable();
    let whole = trades.iter().all(|t| t.qty.fract().is_zero());
    // Bought in whole shares, so a part of one after a split is paid out.
    let pay_part = |one: &mut Measured<'_>, held: Decimal, day| -> Result<Decimal, EngineError> {
        let part = history.in_shares_of(held, day)?.fract();
        let Some((_, close)) = history
            .close_at(day)
            .filter(|_| whole && part > dec!(0.00001))
        else {
            return Ok(held);
        };
        let part = history.in_todays_shares(part, day)?;
        if in_period(day) {
            let cash = times(part, close)?;
            one.result.taken_out = plus(one.result.taken_out, cash)?;
            one.flows.push((day, -cash));
        }
        one.steps.push((day, -part));
        Ok(settled(plus(held, -part)?))
    };
    for trade in trades {
        while let Some(split) = splits.next_if(|s| s.day <= trade.day) {
            held = pay_part(&mut one, held, split.day)?;
        }
        let qty = history.in_todays_shares(trade.qty, trade.day)?;
        if let Some(why) = misfit(trade, qty, history)? {
            return Ok(Err(why));
        }
        let active = in_period(trade.day);
        if active {
            one.in_period = true;
            if !history.prices.contains_key(&trade.day) {
                unchecked.insert(trade.day);
            }
        }
        let gross = trade.value;
        let charge = match trade.charge {
            Charge::Known(c) | Charge::Estimated(c) => c,
            Charge::Unknown => Decimal::ZERO,
        };
        let sum = &mut one.result;
        match trade.side {
            Side::Buy => {
                if active {
                    let paid = plus(gross, charge)?;
                    sum.paid_in = plus(sum.paid_in, paid)?;
                    one.flows.push((trade.day, paid));
                }
                one.steps.push((trade.day, qty));
                held = plus(held, qty)?;
            }
            Side::Sell => {
                if active {
                    let got = plus(gross, -charge)?;
                    sum.taken_out = plus(sum.taken_out, got)?;
                    one.flows.push((trade.day, -got));
                }
                one.steps.push((trade.day, -qty));
                held = settled(plus(held, -qty)?);
            }
        }
        if held < Decimal::ZERO {
            return Ok(Err(format!(
                "on {} the trades sell {} more than they bought before, so earlier buys are missing",
                trade.day,
                history.in_shares_of(-held, trade.day)?
            )));
        }
    }
    for split in splits {
        held = pay_part(&mut one, held, split.day)?;
    }
    if !unchecked.is_empty() {
        one.notes.push(format!(
            "The source has no price of {} on {}, so the trade could not be checked for a missing split.",
            plain_name(id),
            list_days(&unchecked)
        ));
    }
    // One after `as_of` counts as well: the prices before it are restated already.
    let unclear = history
        .splits
        .iter()
        .find(|s| s.ratio.is_none() && !one.held(|d| d < s.day).is_zero());
    if let Some(split) = unclear {
        return Ok(Err(format!(
            "its shares changed on {} in a way that the price source does not explain, such as a demerger",
            split.day
        )));
    }
    if let Some(from) = from {
        let start = from.pred_opt();
        let opening_held = match start {
            Some(start) => one.held(|d| d <= start),
            None => Decimal::ZERO,
        };
        one.steps.retain(|(d, _)| *d >= from);
        if let (Some(start), false) = (start, opening_held.is_zero()) {
            let Some((on, close)) = history.close_at(start) else {
                let last = history.prices.range(..=start).next_back();
                return Ok(Err(match last {
                    Some((day, _)) => {
                        format!("its last known price before {from} is of {day}")
                    }
                    None => format!("no price before {from} is known"),
                }));
            };
            let opening_value = times(opening_held, close)?;
            one.result.paid_in = plus(one.result.paid_in, opening_value)?;
            one.flows.insert(0, (start, opening_value));
            one.steps.insert(0, (start, opening_held));
            one.opening_value = opening_value;
            one.opening_priced_on = Some(on);
            one.in_period = true;
        }
        if !one.in_period {
            return Ok(Ok(one));
        }
    }
    for (ex_day, amount) in &history.dividends {
        let qty = one.held(|d| d < *ex_day);
        if *ex_day > as_of || !in_period(*ex_day) || qty.is_zero() {
            continue;
        }
        let cash = times(qty, *amount)?;
        one.result.dividends = plus(one.result.dividends, cash)?;
        one.flows.push((*ex_day, -cash));
        one.received.push(Received {
            instrument: id.clone(),
            ex_day: *ex_day,
            cash,
        });
    }
    let Some(value) = one.value_at(as_of) else {
        let last = history.prices.range(..=as_of).next_back();
        return Ok(Err(match last {
            Some((day, _)) => format!("its last known price is of {day}"),
            None => format!("no price up to {as_of} is known"),
        }));
    };
    one.notes.extend(one.sudden_fall(from, as_of));
    let holds = !one.held(|_| true).is_zero();
    one.priced_on = history.close_at(as_of).filter(|_| holds).map(|p| p.0);
    one.result.qty = history.in_shares_of(one.held(|_| true), as_of)?;
    one.result.value = value;
    let sum = &mut one.result;
    let out = plus(plus(sum.taken_out, sum.dividends)?, value)?;
    sum.profit = plus(out, -sum.paid_in)?;
    Ok(Ok(one))
}

/// Why the price of `trade` cannot be right for its day: then a split is not known, and every quantity after it
/// would be wrong. `todays_qty` is its quantity in shares of today.
fn misfit(
    trade: &DatedTrade,
    todays_qty: Decimal,
    history: &ShareHistory,
) -> Result<Option<String>, EngineError> {
    /// The other exchange has slightly other prices.
    const SLACK: Decimal = dec!(0.02);
    let Some(range) = history.prices.get(&trade.day) else {
        return Ok(None);
    };
    let price = trade.value.checked_div(todays_qty).ok_or_else(overflow)?;
    let low = times(range.low, Decimal::ONE - SLACK)?;
    let high = times(range.high, Decimal::ONE + SLACK)?;
    Ok((price < low || price > high).then(|| {
        format!(
            "the price of the trade on {} does not fit the prices of that day, so a split, a bonus issue or a \
             demerger may be missing",
            trade.day
        )
    }))
}

/// What one unit of the fund became, with everything it paid out put back into it.
struct Fund<'a> {
    history: &'a ShareHistory,
    /// Days on which an older price was used.
    older: BTreeSet<NaiveDate>,
}

impl Fund<'_> {
    fn level(&self, day: NaiveDate) -> Option<(NaiveDate, Decimal)> {
        let (on, close) = self.history.close_at(day)?;
        let paid = self.history.dividends.iter().filter(|(ex, _)| *ex <= on);
        let level = paid.into_iter().try_fold(close, |level, (ex, amount)| {
            let then = self.history.close_at(*ex)?.1;
            level.checked_mul(Decimal::ONE + amount.checked_div(then)?)
        })?;
        (level > Decimal::ZERO).then_some((on, level))
    }

    /// [`Self::level`] for money that moves on `day`.
    fn level_for_flow(&mut self, day: NaiveDate) -> Option<Decimal> {
        let (on, level) = self.level(day)?;
        if on != day {
            self.older.insert(day);
        }
        Some(level)
    }

    /// The result of `flows` in the fund. `Err` names a day without a price.
    /// `opening_day` is checked against the shares' opening price date instead of flagging weekends.
    fn result(
        &mut self,
        flows: &BTreeMap<NaiveDate, Decimal>,
        opening_day: Option<NaiveDate>,
        as_of: NaiveDate,
        days: i64,
    ) -> Result<Result<IndexResult, NaiveDate>, EngineError> {
        let mut units = Decimal::ZERO;
        let mut ran_out = None;
        let mut moved = Vec::new();
        let mut profit = Decimal::ZERO;
        for (day, amount) in flows {
            let level = if opening_day == Some(*day) {
                self.level(*day).map(|(_, level)| level)
            } else {
                self.level_for_flow(*day)
            };
            let Some(level) = level else {
                return Ok(Err(*day));
            };
            units = plus(units, amount.checked_div(level).ok_or_else(overflow)?)?;
            if times(units, level)? < -dec!(0.005) {
                ran_out = ran_out.or(Some(*day));
            }
            profit = plus(profit, -*amount)?;
            moved.push(CashFlow {
                day: *day,
                amount: -*amount,
            });
        }
        let Some((_, level)) = self.level(as_of) else {
            return Ok(Err(as_of));
        };
        let value = times(units, level)?.round_dp(8).normalize();
        moved.push(CashFlow {
            day: as_of,
            amount: value,
        });
        Ok(Ok(IndexResult {
            value,
            profit: plus(profit, value)?.round_dp(8).normalize(),
            yearly: yearly(&moved, days),
            ran_out,
        }))
    }
}

fn last_of_month(day: NaiveDate) -> Option<NaiveDate> {
    let next = day.checked_add_months(Months::new(1))?.with_day(1)?;
    next.pred_opt()
}

/// What is compared with the index: the shares, and for a strategy the cash beside them.
struct Account<'a> {
    shares: Vec<Measured<'a>>,
    /// The first day and the money of a strategy, and what its trades took from it or gave back.
    cash: Option<(NaiveDate, Decimal, BTreeMap<NaiveDate, Moves>)>,
}

impl Account<'_> {
    fn value_at(&self, day: NaiveDate) -> Option<Decimal> {
        let mut values = self.shares.iter().map(|s| s.value_at(day));
        let shares = values.try_fold(Decimal::ZERO, |sum, v| sum.checked_add(v?))?;
        let Some((_, money, moves)) = self.cash.as_ref().filter(|(begun, ..)| *begun <= day) else {
            return Some(shares);
        };
        moves
            .range(..=day)
            .try_fold(shares.checked_add(*money)?, |sum, (_, m)| {
                sum.checked_add(m.out)?.checked_sub(m.into)
            })
    }
}

/// The most money that was in at one time. `trades` are in the order in which they were made, so that money that
/// goes round several times in one day counts once.
fn most_at_once(trades: &[&DatedTrade], received: &[Received]) -> Result<Decimal, EngineError> {
    let (mut now, mut most) = (Decimal::ZERO, Decimal::ZERO);
    let mut received = received.iter().peekable();
    for trade in trades {
        while let Some(paid) = received.next_if(|p| p.ex_day <= trade.day) {
            now = plus(now, -paid.cash)?;
        }
        let charge = match trade.charge {
            Charge::Known(c) | Charge::Estimated(c) => c,
            Charge::Unknown => Decimal::ZERO,
        };
        now = match trade.side {
            Side::Buy => plus(now, plus(trade.value, charge)?)?,
            Side::Sell => plus(now, plus(-trade.value, charge)?)?,
        };
        most = most.max(now);
    }
    Ok(most)
}

/// Money that went in and out on one day.
#[derive(Clone, Copy, Default)]
struct Moves {
    into: Decimal,
    out: Decimal,
}

/// What one rupee became in the shares and in the fund.
struct Growth {
    own: f64,
    index: f64,
}

/// The growth from the end of `start` to the end of `end`, of the money that was in at each time. It is measured
/// from one move of money to the next, so that neither its size nor its time of the month matters. On the day of
/// a buy the money begins with its price, and in the fund with the close.
///
/// `None` when a price is missing, `Some(None)` when nothing was in.
fn growth(
    account: &Account<'_>,
    moves: &BTreeMap<NaiveDate, Moves>,
    fund: Option<&Fund<'_>>,
    start: NaiveDate,
    end: NaiveDate,
) -> Option<Option<Growth>> {
    let value = |day| account.value_at(day)?.to_f64();
    let level = |day| match fund {
        Some(fund) => fund.level(day)?.1.to_f64(),
        None => Some(1.0),
    };
    let mut grown = Growth {
        own: 1.0,
        index: 1.0,
    };
    let mut invested = false;
    let (mut at, mut worth) = (start, value(start)?);
    let moved = moves.range(start.succ_opt()?..=end);
    let last = (end.succ_opt()?, Moves::default());
    for (day, moved) in moved.map(|(d, m)| (*d, *m)).chain([last]) {
        let before = day.pred_opt()?;
        let quiet = value(before)?;
        if before > at && worth > 0.0 {
            grown.own *= quiet / worth;
            grown.index *= level(before)? / level(at)?;
            invested = true;
        }
        if day > end {
            break;
        }
        let into = moved.into.to_f64()?;
        let capital = quiet + into;
        let now = value(day)?;
        if capital > 0.0 {
            grown.own *= (now + moved.out.to_f64()?) / capital;
            // With nothing in, no price of the day before is needed.
            let carried = if quiet > 0.0 {
                quiet * level(day)? / level(before)?
            } else {
                0.0
            };
            grown.index *= (carried + into) / capital;
            invested = true;
        }
        (at, worth) = (day, now);
    }
    Some(invested.then_some(grown))
}

/// How much better or worse each whole month was than the fund, and how many months could not be compared.
fn compare_months(
    account: &Account<'_>,
    moves: &BTreeMap<NaiveDate, Moves>,
    fund: &Fund<'_>,
    as_of: NaiveDate,
) -> (Vec<f64>, usize) {
    let mut months = Vec::new();
    let mut unknown = 0;
    let Some(mut start) = moves.keys().next().and_then(|d| last_of_month(*d)) else {
        return (months, unknown);
    };
    while let Some(end) = start.succ_opt().and_then(last_of_month) {
        if end > as_of {
            break;
        }
        match growth(account, moves, Some(fund), start, end) {
            Some(grown) => months.extend(grown.map(|g| g.own - g.index)),
            None => unknown += 1,
        }
        start = end;
    }
    (months, unknown)
}

/// The month of `as_of`, up to that day.
fn last_month(
    account: &Account<'_>,
    moves: &BTreeMap<NaiveDate, Moves>,
    fund: Option<&Fund<'_>>,
    as_of: NaiveDate,
) -> Option<MonthResult> {
    let from = as_of.with_day(1)?;
    let start = from.pred_opt()?;
    let grown = growth(account, moves, fund, start, as_of)??;
    let earned = account
        .value_at(as_of)?
        .checked_sub(account.value_at(start)?)?;
    let mut moved = moves.range(from..=as_of);
    let profit = moved.try_fold(earned, |sum, (_, m)| {
        sum.checked_add(m.out)?.checked_sub(m.into)
    })?;
    Some(MonthResult {
        from,
        to: as_of,
        profit,
        change: grown.own - 1.0,
        index: fund.map(|_| grown.index - 1.0),
    })
}

fn list_days(days: &BTreeSet<NaiveDate>) -> String {
    const SHOWN: usize = 3;
    let shown: Vec<String> = days.iter().take(SHOWN).map(ToString::to_string).collect();
    match days.len().saturating_sub(SHOWN) {
        0 => shown.join(", "),
        more => format!("{} and {more} more days", shown.join(", ")),
    }
}

/// `id` as people type it.
#[must_use]
pub fn plain_name(id: &InstrumentId) -> String {
    id.to_string().trim_start_matches("AUTO:").to_string()
}

/// Measure the `trades` of a strategy that began on `begun`, next to `index`.
///
/// Unlike a person's shares, a strategy also decides when to be out of the market, and that is part of what it is
/// judged on. So it has its own money from the first day: the most that its trades had in at one time. The index
/// gets the same money on the first day and keeps it. Dividends are added in cash, on their ex-dates.
///
/// `trades` have to be in the order in which they were made.
pub fn measure_set_aside(
    trades: &[DatedTrade],
    histories: &BTreeMap<InstrumentId, ShareHistory>,
    index: Option<&ShareHistory>,
    left_out: Vec<LeftOut>,
    begun: NaiveDate,
    as_of: NaiveDate,
) -> Result<Returns, EngineError> {
    measure_from(trades, histories, index, left_out, Some(begun), None, as_of)
}

/// [`measure_set_aside`], and the value at the end of each day on which the index or a traded share has a price. The
/// money was all there on the first day, so the growth of the last day is the profit of the whole time.
pub fn measure_set_aside_daily(
    trades: &[DatedTrade],
    histories: &BTreeMap<InstrumentId, ShareHistory>,
    index: Option<&ShareHistory>,
    left_out: Vec<LeftOut>,
    begun: NaiveDate,
    as_of: NaiveDate,
) -> Result<(Returns, Daily), EngineError> {
    let mut daily = Daily::default();
    let returns = measure_with(
        trades,
        histories,
        index,
        left_out,
        Some(begun),
        None,
        as_of,
        Some(&mut daily),
    )?;
    Ok((returns, daily))
}

/// Measure `trades` from the start of `from` through the end of `as_of`, next to `fund`.
///
/// Shares held before `from` count at their closing price of the trading day before (within ten days), as if that
/// money had been put in then. The index fund receives the same starting money on the same day. Dividends, trades
/// and charges count only when they fall into `from..=as_of`.
pub fn measure_period(
    trades: &[DatedTrade],
    histories: &BTreeMap<InstrumentId, ShareHistory>,
    fund: Option<&ShareHistory>,
    left_out: Vec<LeftOut>,
    from: NaiveDate,
    as_of: NaiveDate,
) -> Result<Returns, EngineError> {
    if from > as_of {
        return Err(EngineError::InvalidParameter {
            name: "from",
            detail: format!("{from} is after {as_of}"),
        });
    }
    measure_from(trades, histories, fund, left_out, None, Some(from), as_of)
}

/// Measure `trades` up to the end of `as_of`, next to `fund`. `left_out` are shares that already could not be
/// used, so that the result does not pass for the whole.
///
/// The amounts have to be in one currency. A dividend leaves the account on its ex-date, and the same cash leaves
/// the index then. The index pays no charges for buying and selling.
pub fn measure(
    trades: &[DatedTrade],
    histories: &BTreeMap<InstrumentId, ShareHistory>,
    fund: Option<&ShareHistory>,
    left_out: Vec<LeftOut>,
    as_of: NaiveDate,
) -> Result<Returns, EngineError> {
    measure_from(trades, histories, fund, left_out, None, None, as_of)
}

/// [`measure`], or [`measure_period`] with a `from`, and the value at the end of each day on which the fund or a
/// traded share has a price.
pub fn measure_daily(
    trades: &[DatedTrade],
    histories: &BTreeMap<InstrumentId, ShareHistory>,
    fund: Option<&ShareHistory>,
    left_out: Vec<LeftOut>,
    from: Option<NaiveDate>,
    as_of: NaiveDate,
) -> Result<(Returns, Daily), EngineError> {
    if let Some(from) = from.filter(|from| *from > as_of) {
        return Err(EngineError::InvalidParameter {
            name: "from",
            detail: format!("{from} is after {as_of}"),
        });
    }
    let mut daily = Daily::default();
    let returns = measure_with(
        trades,
        histories,
        fund,
        left_out,
        None,
        from,
        as_of,
        Some(&mut daily),
    )?;
    Ok((returns, daily))
}

/// What the shares and the same money in the fund were worth on each day, and how they grew.
fn day_values(
    account: &Account<'_>,
    moves: &BTreeMap<NaiveDate, Moves>,
    flows: &BTreeMap<NaiveDate, Decimal>,
    fund: Option<&Fund<'_>>,
    as_of: NaiveDate,
) -> Result<Vec<DayValue>, EngineError> {
    let Some(first) = moves.keys().next().copied() else {
        return Ok(Vec::new());
    };
    let shares = account.shares.iter().map(|s| s.history);
    let days: BTreeSet<NaiveDate> = shares
        .chain(fund.map(|f| f.history))
        .flat_map(|h| h.prices.range(first..=as_of).map(|(day, _)| *day))
        .chain([as_of])
        .collect();
    let mut out: Vec<DayValue> = Vec::with_capacity(days.len());
    let mut flows = flows.iter().peekable();
    let mut units = Some(Decimal::ZERO);
    let (mut own, mut index) = (1.0, 1.0);
    let mut before = first.pred_opt().ok_or_else(overflow)?;
    for day in days {
        if let Some(fund) = fund {
            while let Some((on, amount)) = flows.next_if(|(on, _)| **on <= day) {
                units = match (units, fund.level(*on)) {
                    (Some(units), Some((_, level))) => Some(plus(
                        units,
                        amount.checked_div(level).ok_or_else(overflow)?,
                    )?),
                    _ => None,
                };
            }
        }
        // A day whose price is missing is left out, and the next one is measured from the day before it.
        let Some(value) = account.value_at(day) else {
            continue;
        };
        let Some(grown) = growth(account, moves, fund, before, day) else {
            continue;
        };
        if let Some(grown) = grown {
            own *= grown.own;
            index *= grown.index;
        }
        before = day;
        let level = fund.and_then(|f| f.level(day)).map(|(_, level)| level);
        let index_value = match units.zip(level) {
            Some((units, level)) => Some(times(units, level)?.round_dp(8).normalize()),
            None => None,
        };
        out.push(DayValue {
            day,
            value,
            index: index_value,
            growth: own,
            index_growth: fund.map(|_| index),
        });
    }
    Ok(out)
}

fn measure_from(
    trades: &[DatedTrade],
    histories: &BTreeMap<InstrumentId, ShareHistory>,
    fund: Option<&ShareHistory>,
    left_out: Vec<LeftOut>,
    begun: Option<NaiveDate>,
    from: Option<NaiveDate>,
    as_of: NaiveDate,
) -> Result<Returns, EngineError> {
    measure_with(trades, histories, fund, left_out, begun, from, as_of, None)
}

#[expect(clippy::too_many_arguments, reason = "the public functions name them")]
fn measure_with(
    trades: &[DatedTrade],
    histories: &BTreeMap<InstrumentId, ShareHistory>,
    fund: Option<&ShareHistory>,
    left_out: Vec<LeftOut>,
    begun: Option<NaiveDate>,
    from: Option<NaiveDate>,
    as_of: NaiveDate,
    daily: Option<&mut Daily>,
) -> Result<Returns, EngineError> {
    let mut by_share: BTreeMap<&InstrumentId, Vec<&DatedTrade>> = BTreeMap::new();
    for trade in trades.iter().filter(|t| t.day <= as_of) {
        by_share.entry(&trade.instrument).or_default().push(trade);
    }
    let in_period = |day: NaiveDate| from.is_none_or(|f| day >= f);
    let mut out = Returns {
        first_day: None,
        period_from: from,
        opening_value: from.map(|_| Decimal::ZERO),
        opening_priced_on: None,
        priced_on: None,
        as_of,
        paid_in: Decimal::ZERO,
        taken_out: Decimal::ZERO,
        dividends: Decimal::ZERO,
        value: Decimal::ZERO,
        profit: Decimal::ZERO,
        charges: Decimal::ZERO,
        trades: 0,
        charges_estimated: 0,
        charges_unknown: 0,
        yearly: Yearly::NoRate,
        index: None,
        set_aside: None,
        month: None,
        months: Vec::new(),
        verdict: judge(&[], None, None),
        shares: Vec::new(),
        received: Vec::new(),
        left_out,
        notes: Vec::new(),
    };
    let mut measured = Vec::new();
    let mut moves: BTreeMap<NaiveDate, Moves> = BTreeMap::new();
    let (mut bought, mut waited) = (0.0, 0.0);
    for (id, mut own) in by_share {
        // A buy and a sell of one day have no order.
        own.sort_by_key(|t| (t.day, t.side == Side::Sell));
        if let Some(from) = from
            && histories.get(id).is_none_or(|h| h.prices.is_empty())
            && sold_out_before(own.iter().map(|t| (t.day, t.side, t.qty)), from)
        {
            continue;
        }
        let mut one = match measure_one(id, &own, histories.get(id), from, as_of)? {
            Ok(one) => one,
            Err(why) => {
                let share = plain_name(id);
                out.left_out.push(LeftOut { share, why });
                continue;
            }
        };
        if !one.in_period {
            continue;
        }
        let average_days = one.average_days(as_of);
        if one.opening_value > Decimal::ZERO {
            let amount = one.opening_value.to_f64().unwrap_or(0.0);
            bought += amount;
            waited += amount * average_days;
        }
        for trade in own.iter().filter(|t| in_period(t.day)) {
            out.trades += 1;
            match trade.charge {
                Charge::Known(c) => out.charges = plus(out.charges, c)?,
                Charge::Estimated(c) => {
                    out.charges = plus(out.charges, c)?;
                    out.charges_estimated += 1;
                }
                Charge::Unknown => out.charges_unknown += 1,
            }
            if trade.side == Side::Buy {
                let amount = trade.value.to_f64().unwrap_or(0.0);
                bought += amount;
                waited += amount * average_days;
            }
        }
        for (day, amount) in &one.flows {
            let moved = moves.entry(*day).or_default();
            if *amount > Decimal::ZERO {
                moved.into = plus(moved.into, *amount)?;
            } else {
                moved.out = plus(moved.out, -*amount)?;
            }
        }
        out.notes.append(&mut one.notes);
        if let Some(opening) = out.opening_value.as_mut() {
            *opening = plus(*opening, one.opening_value)?;
        }
        out.paid_in = plus(out.paid_in, one.result.paid_in)?;
        out.taken_out = plus(out.taken_out, one.result.taken_out)?;
        out.dividends = plus(out.dividends, one.result.dividends)?;
        out.value = plus(out.value, one.result.value)?;
        out.profit = plus(out.profit, one.result.profit)?;
        out.received.append(&mut one.received);
        out.shares.push(one.result.clone());
        measured.push(one);
    }
    out.received
        .sort_by(|a, b| (a.ex_day, &a.instrument).cmp(&(b.ex_day, &b.instrument)));
    let opening_day = match from {
        Some(from) => {
            out.opening_priced_on = measured.iter().filter_map(|m| m.opening_priced_on).max();
            let start = from.pred_opt();
            if let Some(start) = start
                && out.opening_priced_on.is_some()
            {
                let market_start = fund
                    .and_then(|f| f.prices.range(..=start).next_back())
                    .map(|(day, _)| *day);
                let newest_start = out.opening_priced_on.max(market_start);
                for one in &measured {
                    if let (Some(day), Some(newest)) = (one.opening_priced_on, newest_start)
                        && day < newest
                    {
                        out.notes.push(format!(
                            "The opening price of {} is of {day}, older than the last market day before {from}, {newest}.",
                            plain_name(&one.result.instrument)
                        ));
                    }
                }
                out.first_day = Some(from);
                Some(start)
            } else {
                out.first_day = moves.keys().next().copied();
                match out.first_day {
                    Some(first) if out.left_out.is_empty() => out.notes.push(format!(
                        "No shares were held on {from}. The first trade in this period is on {first}."
                    )),
                    None if out.left_out.is_empty() => out.notes.push(format!(
                        "No shares were held or traded from {from} to {as_of}."
                    )),
                    _ => {}
                }
                None
            }
        }
        None => {
            out.first_day = moves.keys().next().copied();
            None
        }
    };
    out.priced_on = measured.iter().filter_map(|m| m.priced_on).max();
    let market = fund.and_then(|f| f.prices.range(..=as_of).next_back());
    let newest = out.priced_on.max(market.map(|(day, _)| *day));
    for one in &measured {
        if let (Some(day), Some(newest)) = (one.priced_on, newest)
            && day < newest
        {
            out.notes.push(format!(
                "The last price of {} is of {day}, older than the last market day, {newest}.",
                plain_name(&one.result.instrument)
            ));
        }
    }
    let mut days = days_invested(&measured, as_of);
    let mut account = Account {
        shares: measured,
        cash: None,
    };
    if let (Some(begun), Some(first)) = (begun, out.first_day) {
        let begun = begun.min(first);
        let own: BTreeSet<&InstrumentId> = out.shares.iter().map(|s| &s.instrument).collect();
        let in_order: Vec<&DatedTrade> = trades
            .iter()
            .filter(|t| t.day <= as_of && own.contains(&t.instrument))
            .collect();
        let money = most_at_once(&in_order, &out.received)?;
        let once = Moves {
            into: money,
            out: Decimal::ZERO,
        };
        let traded = std::mem::replace(&mut moves, BTreeMap::from([(begun, once)]));
        account.cash = Some((begun, money, traded));
        days = (as_of - begun).num_days();
        out.first_day = Some(begun);
        out.set_aside = Some(money);
        out.value = plus(money, out.profit)?;
    }
    // Money put in on each day, less what was taken out.
    let flows: BTreeMap<NaiveDate, Decimal> = moves
        .iter()
        .map(|(day, m)| Ok((*day, plus(m.into, -m.out)?)))
        .collect::<Result<_, EngineError>>()?;

    let mut moved: Vec<CashFlow> = flows
        .iter()
        .map(|(day, amount)| CashFlow {
            day: *day,
            amount: -*amount,
        })
        .collect();
    moved.push(CashFlow {
        day: as_of,
        amount: out.value,
    });
    out.yearly = yearly(&moved, days);
    let rated = matches!(out.yearly, Yearly::Rate { .. });
    if rated && out.set_aside.is_none() && waited < 365.0 * bought {
        out.notes.push(format!(
            "On average the money was in for {:.0} days, less than a year, so the yearly number says little.",
            waited / bought
        ));
    }

    let mut missing = None;
    if let (Some(history), false) = (fund, flows.is_empty()) {
        let mut fund = Fund {
            history,
            older: BTreeSet::new(),
        };
        match fund.result(&flows, opening_day, as_of, days)? {
            Ok(index) => {
                out.index = Some(index);
                out.month = last_month(&account, &moves, Some(&fund), as_of);
                let (months, unknown) = compare_months(&account, &moves, &fund, as_of);
                out.months = months;
                if unknown > 0 {
                    let s = if unknown == 1 { "" } else { "s" };
                    out.notes.push(format!(
                        "{unknown} month{s} could not be compared with the index, because a price is missing."
                    ));
                    missing = Some(format!("how {unknown} month{s} compared with the index"));
                }
                if let (Some(start), Some(priced)) = (opening_day, out.opening_priced_on)
                    && let Some((on, _)) = fund.level(start)
                    && on < priced
                {
                    fund.older.insert(priced);
                }
                if let (Some(priced), Some((on, _))) = (out.priced_on, fund.level(as_of))
                    && on < priced
                {
                    fund.older.insert(priced);
                }
                if !fund.older.is_empty() {
                    out.notes.push(format!(
                        "The index fund has no price for {}. Its last close before is used.",
                        list_days(&fund.older)
                    ));
                }
            }
            Err(day) => {
                out.notes.push(format!(
                    "No comparison with the index: the fund has no price for {day} or the ten days before."
                ));
                missing = Some(format!("the price of the index fund on {day}"));
            }
        }
    }
    if let Some(daily) = daily {
        let mut fund = fund.filter(|_| out.index.is_some()).map(|history| Fund {
            history,
            older: BTreeSet::new(),
        });
        if let Some(fund) = &mut fund {
            for one in &account.shares {
                let mut flows: BTreeMap<NaiveDate, Decimal> = BTreeMap::new();
                for (day, amount) in &one.flows {
                    let sum = flows.entry(*day).or_default();
                    *sum = plus(*sum, *amount)?;
                }
                if let Ok(index) = fund.result(&flows, opening_day, as_of, days)? {
                    daily
                        .in_index
                        .insert(one.result.instrument.clone(), index.profit);
                }
            }
        }
        daily.days = day_values(&account, &moves, &flows, fund.as_ref(), as_of)?;
    }
    if out.index.is_none() && !flows.is_empty() {
        out.month = last_month(&account, &moves, None, as_of);
    }
    if let Some(first) = out.left_out.first() {
        let others = match out.left_out.len() - 1 {
            0 => String::new(),
            1 => " and 1 other share".into(),
            n => format!(" and {n} other shares"),
        };
        missing = Some(format!("what {}{others} earned", first.share));
    }
    let ahead = out.index.as_ref().map(|i| out.profit > i.profit);
    out.verdict = judge(&out.months, ahead, missing.as_deref());
    Ok(out)
}

#[cfg(test)]
#[path = "returns_tests.rs"]
mod tests;
