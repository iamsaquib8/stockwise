//! How saved signals turned out 20 trading days later, against ordinary days of the same shares.
//!
//! The clock starts at the first open after the signal was saved, never at the price of the signal,
//! which was gone by then. All prices are those of today's history, so a split between the two ends
//! changes nothing. Nothing here is about the exits of the rule: every signal gets the same 20 days.

use crate::costs::CostModel;
use crate::signal::Answer;
use crate::signal_log::LogEntry;
use crate::today::utc_day_index;
use chrono::NaiveDate;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal_macros::dec;
use std::collections::{BTreeMap, BTreeSet};
use stockwise_types::{Bar, Currency, Dividend, InstrumentId, Price, Qty, Side};

/// Trading days from the first open to the last close, both days included.
pub const HORIZON: usize = 20;
/// Fewer finished ENTER signals than this are too few to conclude anything.
pub const MIN_SIGNALS: usize = 30;
/// Signals of the same day share the news of that day, so many of them can still be one event.
pub const MIN_SIGNAL_DAYS: usize = 10;
/// A share whose last price is this much older than its market's has no price any more.
const GONE_DAYS: i64 = 10;

/// What is known today about one share since its first saved signal.
#[derive(Debug, Clone)]
pub struct SharePrices {
    /// Finished days with an official close, sorted by time.
    pub bars: Vec<Bar>,
    pub dividends: Vec<Dividend>,
    /// The days of its market index, which are the trading days of the market too.
    pub index: Option<Vec<Bar>>,
    /// The charges of its trades.
    pub cost_model: CostModel,
}

/// The days after a signal.
#[derive(Debug, Clone, PartialEq)]
pub struct Turned {
    /// Open time of the first day, whose open is the price paid.
    pub from_ns: i64,
    /// Open time of the last day, whose close is the price got.
    pub to_ns: i64,
    /// Change of the price in percent, with dividends and before costs.
    pub return_pct: f64,
    /// Points ahead of the index over the same days.
    pub against_index: Option<f64>,
}

/// What became of a signal.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Done(Turned),
    /// So many of the trading days are over.
    Waiting {
        days: usize,
    },
    /// The share has no price any more, or never had one.
    NoPrice,
}

/// A saved ENTER or EXIT.
#[derive(Debug, Clone, PartialEq)]
pub struct ScoredSignal {
    pub entry: LogEntry,
    pub outcome: Outcome,
}

/// The averages of several signals or days.
#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    pub count: usize,
    pub average_pct: f64,
    /// Average points ahead of the index, for those that have one.
    pub against_index: Option<f64>,
    pub with_index: usize,
    /// How many of `with_index` did better than the index.
    pub ahead: usize,
}

/// What the ENTER signals are worth.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// So many finished signals can be compared, from so many different days.
    TooFew { signals: usize, days: usize },
    /// Without an index a rising market looks like a good rule.
    NoIndex,
    /// Points ahead of ordinary days, not more than buying and selling costs.
    NotWorthTrading { points: f64, cost: f64 },
    /// Points ahead of ordinary days, more than buying and selling costs.
    Better { points: f64, cost: f64 },
}

/// How the saved signals of one rule turned out.
#[derive(Debug, Clone, PartialEq)]
pub struct Score {
    /// Every ENTER and EXIT, the newest first. One that waited for days is here once.
    pub signals: Vec<ScoredSignal>,
    /// Finished signals. `None` when there are none.
    pub enter: Option<Group>,
    pub exit: Option<Group>,
    /// Ordinary days of the shares with a finished ENTER: every day since the first check of the share
    /// on which no ENTER began. `count` is the number of days. In the averages each share weighs as much
    /// as it has finished ENTER signals, so that a share that always rises proves nothing.
    pub ordinary: Option<Group>,
    /// Different trading days and shares that were checked, those with HOLD and OUT included.
    pub days: usize,
    pub shares: usize,
    /// Finished ENTER signals that the verdict is about: those with an index and ordinary days.
    pub compared: usize,
    pub verdict: Verdict,
}

/// Score `entries`, which are saved signals of one rule, with `prices` for each share. `now_ns` tells
/// whether a share without an index still has prices.
#[must_use]
pub fn score(
    entries: &[LogEntry],
    prices: &BTreeMap<InstrumentId, SharePrices>,
    now_ns: i64,
) -> Score {
    let mut by_share: BTreeMap<&InstrumentId, Vec<&LogEntry>> = BTreeMap::new();
    for entry in entries {
        by_share.entry(&entry.instrument).or_default().push(entry);
    }
    let shares = by_share.len();
    let mut signals = Vec::new();
    let mut ordinary = Vec::new();
    let mut compared = Vec::new();
    for (id, mut entries) in by_share {
        entries.sort_by_key(|entry| entry.day);
        let share = prices.get(id);
        let of_share: Vec<ScoredSignal> = distinct(&entries)
            .into_iter()
            .map(|entry| ScoredSignal {
                entry: entry.clone(),
                outcome: share.map_or(Outcome::NoPrice, |share| {
                    share.outcome(entry.made_at_ns, now_ns)
                }),
            })
            .collect();
        let enters: Vec<(&LogEntry, &Turned)> = finished(&of_share, &Answer::Enter).collect();
        if let Some(share) = share
            && !enters.is_empty()
        {
            let days = share.ordinary_days(&entries);
            if let Some(average) = Group::of(days.iter()) {
                for (entry, turned) in enters {
                    let cost = share.round_trip_pct(turned.from_ns, entry.currency);
                    compared.push(Compared {
                        day: began(entry),
                        points: difference(turned.against_index, average.against_index),
                        cost,
                        ordinary: average.clone(),
                    });
                }
                ordinary.push(average);
            }
        }
        signals.extend(of_share);
    }
    signals.sort_by(|a, b| {
        let key = |s: &ScoredSignal| (s.entry.day, s.entry.made_at_ns);
        key(b).cmp(&key(a))
    });
    let group = |answer| Group::of(finished(&signals, &answer).map(|(_, turned)| turned));
    let (enter, exit) = (group(Answer::Enter), group(Answer::Exit));
    let days: BTreeSet<_> = entries.iter().map(|entry| entry.day).collect();
    Score {
        verdict: verdict(enter.as_ref(), &compared),
        ordinary: weighted(&ordinary, &compared),
        signals,
        enter,
        exit,
        days: days.len(),
        shares,
        compared: usable(&compared).count(),
    }
}

/// ENTER and EXIT among `entries` of one share, sorted by day. One that was saved on several days,
/// because too little was traded to fill it, counts once, from the first time it was saved.
fn distinct<'a>(entries: &[&'a LogEntry]) -> Vec<&'a LogEntry> {
    let mut seen = BTreeSet::new();
    let signals = entries.iter().copied().filter(|entry| {
        matches!(entry.answer, Answer::Enter | Answer::Exit)
            && seen.insert((entry.answer.key(), began(entry)))
    });
    signals.collect()
}

/// The day the rule gave the signal, which is before the day it was saved for while an order waits.
fn began(entry: &LogEntry) -> NaiveDate {
    entry.since.unwrap_or(entry.day)
}

fn finished<'a>(
    signals: &'a [ScoredSignal],
    answer: &Answer,
) -> impl Iterator<Item = (&'a LogEntry, &'a Turned)> {
    signals
        .iter()
        .filter_map(move |signal| match &signal.outcome {
            Outcome::Done(turned) if signal.entry.answer == *answer => {
                Some((&signal.entry, turned))
            }
            _ => None,
        })
}

/// A finished ENTER beside the ordinary days of its share.
struct Compared {
    /// The day the rule gave it. Not that of the first open, which comes later for a suspended share.
    day: NaiveDate,
    /// Points ahead of the ordinary days, both against the index.
    points: Option<f64>,
    /// Of buying and selling, in percent.
    cost: Option<f64>,
    ordinary: Group,
}

fn mean(values: impl Iterator<Item = f64>) -> Option<f64> {
    let (sum, count) = values.fold((0.0, 0_u32), |(sum, n), value| (sum + value, n + 1));
    (count > 0).then(|| sum / f64::from(count))
}

fn difference(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    Some(a? - b?)
}

fn weighted(shares: &[Group], compared: &[Compared]) -> Option<Group> {
    let averages = || compared.iter().map(|signal| &signal.ordinary);
    let sum = |of: fn(&Group) -> usize| shares.iter().map(of).sum();
    Some(Group {
        count: sum(|group| group.count),
        average_pct: mean(averages().map(|group| group.average_pct))?,
        against_index: mean(averages().filter_map(|group| group.against_index)),
        with_index: sum(|group| group.with_index),
        ahead: sum(|group| group.ahead),
    })
}

/// The day, the points and the cost of those that can be compared.
fn usable(compared: &[Compared]) -> impl Iterator<Item = (NaiveDate, f64, f64)> {
    let numbers = |signal: &Compared| Some((signal.day, signal.points?, signal.cost?));
    compared.iter().filter_map(numbers)
}

fn verdict(enter: Option<&Group>, compared: &[Compared]) -> Verdict {
    if enter.is_some_and(|group| group.count >= MIN_SIGNALS && group.with_index == 0) {
        return Verdict::NoIndex;
    }
    let usable: Vec<(NaiveDate, f64, f64)> = usable(compared).collect();
    let days: BTreeSet<NaiveDate> = usable.iter().map(|(day, ..)| *day).collect();
    let averages = (
        mean(usable.iter().map(|(_, points, _)| *points)),
        mean(usable.iter().map(|(_, _, cost)| *cost)),
    );
    match averages {
        (Some(points), Some(cost))
            if usable.len() >= MIN_SIGNALS && days.len() >= MIN_SIGNAL_DAYS =>
        {
            if points > cost {
                Verdict::Better { points, cost }
            } else {
                Verdict::NotWorthTrading { points, cost }
            }
        }
        _ => Verdict::TooFew {
            signals: usable.len(),
            days: days.len(),
        },
    }
}

impl Group {
    fn of<'a>(turned: impl Iterator<Item = &'a Turned>) -> Option<Self> {
        let turned: Vec<&Turned> = turned.collect();
        let against = || turned.iter().filter_map(|t| t.against_index);
        Some(Self {
            count: turned.len(),
            average_pct: mean(turned.iter().map(|t| t.return_pct))?,
            against_index: mean(against()),
            with_index: against().count(),
            ahead: against().filter(|points| *points > 0.0).count(),
        })
    }
}

fn day(bar: &Bar) -> i64 {
    utc_day_index(bar.open_ts_ns)
}

/// Change from the open of `first` to the close of `last` and `paid`, in percent.
fn change_pct(first: &Bar, last: &Bar, paid: Decimal) -> Option<f64> {
    let open = first.open.as_decimal();
    let end = last.close.as_decimal().checked_add(paid)?;
    let change = end.checked_sub(open)?.checked_div(open)?;
    change.checked_mul(Decimal::ONE_HUNDRED)?.to_f64()
}

impl SharePrices {
    /// What became of a signal that was saved at `made_at_ns`.
    fn outcome(&self, made_at_ns: i64, now_ns: i64) -> Outcome {
        let first = self.first_after(made_at_ns);
        if let Some(turned) = self.turned(first) {
            return Outcome::Done(turned);
        }
        let newest = self
            .index
            .iter()
            .flatten()
            .last()
            .map_or(now_ns, |bar| bar.open_ts_ns);
        let last = self.bars.last().map(day);
        if last.is_none_or(|last| utc_day_index(newest) - last > GONE_DAYS) {
            return Outcome::NoPrice;
        }
        let days = self.bars.get(first).map_or(0, |bar| {
            let (days, from) = self.trading_days(day(bar));
            days.len() - from
        });
        Outcome::Waiting {
            days: days.min(HORIZON),
        }
    }

    /// Place of the first bar that opened after `ns`.
    fn first_after(&self, ns: i64) -> usize {
        self.bars.partition_point(|bar| bar.open_ts_ns <= ns)
    }

    /// The trading days, and the place of `first` among them: the days of the index, so that days on which
    /// only this share did not trade pass as well. Without an index for these days they are its own.
    fn trading_days(&self, first: i64) -> (&[Bar], usize) {
        let days = self.index_from(first).unwrap_or(&self.bars);
        (days, days.partition_point(|bar| day(bar) < first))
    }

    /// The index, when it goes back to the day `first`.
    fn index_from(&self, first: i64) -> Option<&[Bar]> {
        let index = self.index.as_deref()?;
        index.first().filter(|bar| day(bar) <= first).map(|_| index)
    }

    /// The trading days from the bar at `first` on. When the share did not trade on the last of them, the
    /// next day on which it did ends it: nobody could sell before.
    fn turned(&self, first: usize) -> Option<Turned> {
        let start = self.bars.get(first)?;
        let from = day(start);
        let (days, place) = self.trading_days(from);
        let until = day(days.get(place + HORIZON - 1)?);
        let end = self.bars[first..].iter().find(|bar| day(bar) >= until)?;
        let held = from + 1..=day(end);
        let paid = self.dividends.iter();
        let paid = paid.filter(|paid| held.contains(&utc_day_index(paid.ex_ns)));
        let paid = paid.fold(Decimal::ZERO, |sum, paid| sum.saturating_add(paid.amount));
        let return_pct = change_pct(start, end, paid)?;
        let of_index = self.index_from(from).and_then(|index| {
            // One that is not updated yet would be compared over fewer days than the share.
            index.last().filter(|bar| day(bar) >= day(end))?;
            let first = index.iter().find(|bar| day(bar) >= from)?;
            let last = index.iter().rfind(|bar| day(bar) <= day(end))?;
            change_pct(first, last, Decimal::ZERO)
        });
        Some(Turned {
            from_ns: start.open_ts_ns,
            to_ns: end.open_ts_ns,
            return_pct,
            against_index: of_index.map(|index| return_pct - index),
        })
    }

    /// The finished 20 days from each day since the first of `entries`, but not from one on which an ENTER
    /// among them began.
    fn ordinary_days(&self, entries: &[&LogEntry]) -> Vec<Turned> {
        let signals = distinct(entries).into_iter();
        let enters = signals.filter(|entry| entry.answer == Answer::Enter);
        let began: BTreeSet<usize> = enters.map(|e| self.first_after(e.made_at_ns)).collect();
        let first = entries.iter().map(|entry| entry.made_at_ns).min();
        let first = first.map_or(self.bars.len(), |ns| self.first_after(ns));
        (first..self.bars.len())
            .filter(|place| !began.contains(place))
            .map_while(|place| self.turned(place))
            .collect()
    }

    /// Fees and slippage of buying at the open of the bar at `open_ns` and selling at the same price, in
    /// percent, for 100,000, or 100 times that price if it is more. `signal check` takes the highest price of
    /// its five years, which the log does not have. Only charges with a fixed part can differ.
    pub(crate) fn round_trip_pct(&self, open_ns: i64, currency: Currency) -> Option<f64> {
        let price = self.bars[self.first_after(open_ns - 1)].open;
        let account = price
            .as_decimal()
            .checked_mul(Decimal::ONE_HUNDRED)?
            .max(dec!(100_000));
        let qty = Qty::new(account.checked_div(price.as_decimal())?);
        let costs = self.cost_model.at(open_ns);
        let trade = |side| -> Option<(Price, Decimal)> {
            let price = costs.try_fill_price(side, price)?;
            let fees = costs.checked_fees(side, price, qty, Decimal::ONE, currency)?;
            Some((price, fees.amount))
        };
        let ((buy, buy_fees), (sell, sell_fees)) = (trade(Side::Buy)?, trade(Side::Sell)?);
        let lost = buy.as_decimal().checked_sub(sell.as_decimal())?;
        let cost = lost.checked_mul(qty.as_decimal())?;
        let cost = cost.checked_add(buy_fees)?.checked_add(sell_fees)?;
        let part = cost.checked_div(account)?;
        part.checked_mul(Decimal::ONE_HUNDRED)?.to_f64()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Answer;
    use chrono::DateTime;
    use rust_decimal::prelude::FromPrimitive;
    use rust_decimal_macros::dec;
    use stockwise_types::Price;

    const DAY_NS: i64 = 86_400_000_000_000;
    const OPEN_NS: i64 = DAY_NS / 2;
    const HOUR_NS: i64 = DAY_NS / 24;

    fn id(symbol: &str) -> InstrumentId {
        symbol.parse().unwrap()
    }

    /// A bar on day `n` that opens and closes at these prices.
    fn bar(symbol: &str, n: i64, open: Decimal, close: Decimal) -> Bar {
        let price = |p| Price::try_new(p).unwrap();
        Bar {
            instrument: id(symbol),
            open_ts_ns: n * DAY_NS + OPEN_NS,
            close_ts_ns: n * DAY_NS + OPEN_NS + 6 * HOUR_NS,
            open: price(open),
            high: price(open.max(close)),
            low: price(open.min(close)),
            close: price(close),
            volume: dec!(1000),
        }
    }

    /// Days 1 to `last` at a price that never moves.
    fn flat(symbol: &str, last: i64, price: Decimal) -> Vec<Bar> {
        (1..=last).map(|n| bar(symbol, n, price, price)).collect()
    }

    /// `answer` for day `n`, saved in the evening.
    fn entry(symbol: &str, n: i64, answer: Answer) -> LogEntry {
        let day = DateTime::from_timestamp_nanos(n * DAY_NS).date_naive();
        LogEntry {
            made_at_ns: n * DAY_NS + 22 * HOUR_NS,
            day,
            since: Some(day),
            instrument: id(symbol),
            currency: "USD".parse().unwrap(),
            answer,
            close: dec!(100),
            official_close: true,
            source: "yahoo".into(),
            strategy: "quick".into(),
            settings: "sma_cross fast=2 slow=3".into(),
            settings_hash: "abc".into(),
            version: "0.9.0".into(),
        }
    }

    fn free() -> CostModel {
        CostModel::none()
    }

    /// Prices without dividends and costs.
    fn prices(bars: Vec<Bar>, index: Option<Vec<Bar>>) -> SharePrices {
        SharePrices {
            bars,
            dividends: Vec::new(),
            index,
            cost_model: free(),
        }
    }

    /// Scored on the evening of the last bar.
    fn of(entries: &[LogEntry], shares: Vec<SharePrices>) -> Score {
        let last = shares.iter().filter_map(|share| share.bars.last());
        let now_ns = last.map(|bar| bar.close_ts_ns).max().unwrap();
        let shares = shares
            .into_iter()
            .map(|p| (p.bars[0].instrument.clone(), p));
        score(entries, &shares.collect(), now_ns)
    }

    /// What became of one ENTER for day 5.
    fn one(share: SharePrices) -> Outcome {
        let score = of(&[entry("AAPL", 5, Answer::Enter)], vec![share]);
        assert_eq!(score.signals.len(), 1);
        score.signals[0].outcome.clone()
    }

    fn done(outcome: &Outcome) -> &Turned {
        match outcome {
            Outcome::Done(turned) => turned,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn it_counts_from_the_next_open_to_the_twentieth_close() {
        // The close of the signal's own day and the days after day 25 must not matter.
        let mut bars = flat("AAPL", 40, dec!(1));
        bars[4] = bar("AAPL", 5, dec!(7), dec!(7));
        bars[5] = bar("AAPL", 6, dec!(100), dec!(90));
        bars[24] = bar("AAPL", 25, dec!(105), dec!(110));
        let outcome = one(prices(bars, None));
        let turned = done(&outcome);
        assert_eq!(turned.return_pct, 10.0);
        assert_eq!(turned.from_ns, 6 * DAY_NS + OPEN_NS);
        assert_eq!(turned.to_ns, 25 * DAY_NS + OPEN_NS);
        assert_eq!(turned.against_index, None);
    }

    #[test]
    fn a_late_check_starts_after_it_was_saved() {
        let mut bars = flat("AAPL", 40, dec!(1));
        bars[6] = bar("AAPL", 7, dec!(100), dec!(100));
        bars[25] = bar("AAPL", 26, dec!(100), dec!(120));
        // Saved an hour after the market opened on day 6.
        let mut late = entry("AAPL", 5, Answer::Enter);
        late.made_at_ns = 6 * DAY_NS + OPEN_NS + HOUR_NS;
        let score = of(&[late], vec![prices(bars, None)]);
        assert_eq!(done(&score.signals[0].outcome).return_pct, 20.0);
    }

    #[test]
    fn nineteen_days_are_waiting_and_in_no_average() {
        let wait = one(prices(flat("AAPL", 24, dec!(100)), None));
        assert_eq!(wait, Outcome::Waiting { days: 19 });
        let bars = flat("AAPL", 24, dec!(100));
        let score = of(&[entry("AAPL", 5, Answer::Enter)], vec![prices(bars, None)]);
        assert!(score.enter.is_none() && score.ordinary.is_none());
        assert_eq!(
            score.verdict,
            Verdict::TooFew {
                signals: 0,
                days: 0
            }
        );
        // On the evening of the signal its first day has not begun.
        let new = one(prices(
            flat("AAPL", 5, dec!(100)),
            Some(flat("^GSPC", 5, dec!(1))),
        ));
        assert_eq!(new, Outcome::Waiting { days: 0 });
        done(&one(prices(flat("AAPL", 25, dec!(100)), None)));
    }

    #[test]
    fn a_dividend_counts_when_the_share_was_held_the_day_before() {
        for (day, want) in [(5, 0.0), (6, 0.0), (7, 2.0), (25, 2.0), (26, 0.0)] {
            // Sources stamp them at midnight or at the open.
            for time in [0, OPEN_NS] {
                let mut share = prices(flat("AAPL", 40, dec!(100)), None);
                share.dividends = vec![Dividend {
                    instrument: id("AAPL"),
                    ex_ns: day * DAY_NS + time,
                    amount: dec!(2),
                }];
                assert_eq!(done(&one(share)).return_pct, want, "day {day}");
            }
        }
    }

    /// Sydney opens at 23:00 UTC on the day before in summer, and at midnight after the clocks change.
    #[test]
    fn a_change_of_the_clocks_in_sydney_moves_no_day() {
        // Weekdays only. The clocks change on the weekend after the tenth of them.
        let bars: Vec<Bar> = (0..40)
            .map(|n| {
                let price = if n == 25 { dec!(110) } else { dec!(100) };
                let mut bar = bar("BHP.AX", n + 2 * (n / 5) + 4, dec!(100), price);
                bar.open_ts_ns -= OPEN_NS + if n < 10 { HOUR_NS } else { 0 };
                bar.close_ts_ns = bar.open_ts_ns + 6 * HOUR_NS;
                bar
            })
            .collect();
        let signal = LogEntry {
            made_at_ns: bars[5].close_ts_ns + HOUR_NS,
            ..entry("BHP.AX", 9, Answer::Enter)
        };
        // Sources stamp a dividend like the open of its ex-date: the first day pays nothing.
        for (place, want) in [(6, 10.0), (7, 12.0), (10, 12.0), (25, 12.0), (26, 10.0)] {
            let mut share = prices(bars.clone(), None);
            share.dividends = vec![Dividend {
                instrument: id("BHP.AX"),
                ex_ns: bars[place].open_ts_ns,
                amount: dec!(2),
            }];
            let score = of(std::slice::from_ref(&signal), vec![share]);
            let turned = done(&score.signals[0].outcome);
            assert_eq!(turned.to_ns, bars[25].open_ts_ns);
            assert_eq!(turned.return_pct, want, "dividend on day {place}");
        }
    }

    #[test]
    fn a_split_changes_nothing() {
        let rise = |scale: Decimal| {
            let bars = (1..=40).map(|n| {
                let price = (dec!(100) + Decimal::from(n)) / scale;
                bar("AAPL", n, price, price)
            });
            let bars: Vec<Bar> = bars.collect();
            done(&one(prices(bars, None))).return_pct
        };
        // The log has the price from before the split, and today's prices are all from after it.
        assert_eq!(rise(dec!(1)), rise(dec!(10)));
    }

    #[test]
    fn the_index_is_taken_over_the_same_days() {
        let mut index = flat("^GSPC", 40, dec!(1));
        index[5] = bar("^GSPC", 6, dec!(200), dec!(1));
        index[24] = bar("^GSPC", 25, dec!(1), dec!(210));
        let mut bars = flat("AAPL", 40, dec!(100));
        bars[24] = bar("AAPL", 25, dec!(100), dec!(120));
        let outcome = one(prices(bars, Some(index)));
        assert_eq!(done(&outcome).return_pct, 20.0);
        assert_eq!(done(&outcome).against_index, Some(15.0));
    }

    #[test]
    fn days_on_which_only_the_share_did_not_trade_still_pass() {
        let index = || Some(flat("^GSPC", 60, dec!(1)));
        // Suspended on day 25, and 30% lower when it trades again on day 28.
        let mut bars = flat("AAPL", 60, dec!(100));
        bars.retain(|bar| !(25..28).contains(&(bar.open_ts_ns / DAY_NS)));
        for bar in bars.iter_mut().filter(|bar| bar.open_ts_ns / DAY_NS >= 28) {
            *bar = self::bar("AAPL", bar.open_ts_ns / DAY_NS, dec!(70), dec!(70));
        }
        let outcome = one(prices(bars, index()));
        assert_eq!(done(&outcome).return_pct, -30.0);
        assert_eq!(done(&outcome).to_ns, 28 * DAY_NS + OPEN_NS);
        // Suspended right after the signal: it is bought when it trades again.
        let mut bars = flat("AAPL", 60, dec!(100));
        bars.retain(|bar| !(6..9).contains(&(bar.open_ts_ns / DAY_NS)));
        let outcome = one(prices(bars, index()));
        assert_eq!(done(&outcome).from_ns, 9 * DAY_NS + OPEN_NS);
        assert_eq!(done(&outcome).to_ns, 28 * DAY_NS + OPEN_NS);
    }

    #[test]
    fn a_share_that_vanished_is_counted_and_named() {
        let index = |last| Some(flat("^GSPC", last, dec!(1)));
        let gone = |last| one(prices(flat("AAPL", 15, dec!(100)), index(last)));
        // The next days can still bring a price.
        assert_eq!(gone(25), Outcome::Waiting { days: 20 });
        assert_eq!(gone(26), Outcome::NoPrice);
        // Without an index the clock tells it.
        let share = [(id("AAPL"), prices(flat("AAPL", 15, dec!(100)), None))].into();
        let score = super::score(&[entry("AAPL", 5, Answer::Enter)], &share, 27 * DAY_NS);
        assert_eq!(score.signals[0].outcome, Outcome::NoPrice);
        // No prices at all.
        let entries = [
            entry("AAPL", 5, Answer::Enter),
            entry("AAPL", 9, Answer::Exit),
        ];
        let score = super::score(&entries, &BTreeMap::new(), 50 * DAY_NS);
        assert!(score.signals.iter().all(|s| s.outcome == Outcome::NoPrice));
        assert!(score.enter.is_none() && score.exit.is_none());
    }

    #[test]
    fn a_signal_that_waits_for_days_is_one_signal() {
        let bars = || vec![prices(flat("AAPL", 40, dec!(100)), None)];
        let first = entry("AAPL", 5, Answer::Exit);
        let mut second = entry("AAPL", 6, Answer::Exit);
        second.since = first.since;
        let score = of(&[second.clone(), first.clone()], bars());
        assert_eq!(score.signals.len(), 1);
        assert_eq!(score.signals[0].entry, first);
        // Nobody checked on the first day.
        let score = of(&[second.clone()], bars());
        assert_eq!(score.signals[0].entry, second);
        // The next signal of the share is another one.
        let score = of(&[entry("AAPL", 9, Answer::Exit), first], bars());
        assert_eq!(score.signals.len(), 2);
    }

    #[test]
    fn hold_and_out_are_no_signals() {
        let entries = [
            entry("AAPL", 5, Answer::Hold),
            entry("AAPL", 6, Answer::Out),
        ];
        let score = of(&entries, vec![prices(flat("AAPL", 60, dec!(100)), None)]);
        assert_eq!(score.signals, []);
        assert_eq!((score.days, score.shares), (2, 1));
        assert!(score.enter.is_none() && score.ordinary.is_none());
    }

    #[test]
    fn ordinary_days_are_the_other_days_of_the_share_since_the_first_check() {
        // Bought on day 6 it gains 10%. Bought on any other day it gains nothing.
        let mut bars = flat("AAPL", 40, dec!(100));
        bars[5] = bar("AAPL", 6, dec!(50), dec!(100));
        // Before the first check, a day that would change the average.
        bars[1] = bar("AAPL", 2, dec!(1), dec!(100));
        let entries = [
            entry("AAPL", 3, Answer::Out),
            entry("AAPL", 5, Answer::Enter),
        ];
        let score = of(&entries, vec![prices(bars, None)]);
        assert_eq!(score.enter.as_ref().unwrap().average_pct, 100.0);
        let ordinary = score.ordinary.unwrap();
        assert_eq!(ordinary.average_pct, 0.0);
        // Days 4 to 21 can be followed for 20 days, and day 6 is the signal's own.
        assert_eq!(ordinary.count, 17);
    }

    #[test]
    fn each_signal_is_compared_with_its_own_share() {
        // MSFT doubles over any 20 days and AAPL stands still. Three signals on MSFT and one on AAPL are
        // worth nothing: a plain average over all days of both would find 25 points here.
        let doubling: Vec<Bar> = (1..=60)
            .map(|n| {
                let price = |n: i64| {
                    let price = 100.0 * 2.0_f64.powf(n as f64 / 20.0);
                    Decimal::from_f64(price).unwrap()
                };
                bar("MSFT", n, price(n - 1), price(n))
            })
            .collect();
        let entries = [
            entry("MSFT", 5, Answer::Enter),
            entry("MSFT", 9, Answer::Enter),
            entry("MSFT", 14, Answer::Enter),
            entry("AAPL", 5, Answer::Enter),
        ];
        let index = |last| Some(flat("^GSPC", last, dec!(1)));
        let shares = vec![
            prices(doubling, index(60)),
            prices(flat("AAPL", 60, dec!(100)), index(60)),
        ];
        let score = of(&entries, shares);
        let (enter, ordinary) = (score.enter.unwrap(), score.ordinary.unwrap());
        assert!((enter.average_pct - 75.0).abs() < 1e-6, "{enter:?}");
        assert!((ordinary.average_pct - 75.0).abs() < 1e-6, "{ordinary:?}");
        assert_eq!((enter.count, enter.ahead, enter.with_index), (4, 3, 4));
    }

    /// `n` ENTER signals, one a week, each followed by a gain of `gain` percent on its first day while
    /// all other days stand still.
    fn weekly(n: i64, gain: Decimal, cost_model: CostModel) -> Score {
        let last = n * 30 + 60;
        let mut bars = flat("AAPL", last, dec!(100));
        let mut entries = vec![entry("AAPL", 2, Answer::Out)];
        for signal in 1..=n {
            let day = signal * 30;
            entries.push(entry("AAPL", day - 1, Answer::Enter));
            let low = dec!(100) / (dec!(1) + gain / dec!(100));
            bars[usize::try_from(day - 1).unwrap()] = bar("AAPL", day, low, dec!(100));
        }
        let mut share = prices(bars, Some(flat("^GSPC", last, dec!(1))));
        share.cost_model = cost_model;
        of(&entries, vec![share])
    }

    #[test]
    fn twenty_nine_signals_are_too_few_and_thirty_are_not() {
        let few = weekly(29, dec!(5), free());
        let want = Verdict::TooFew {
            signals: 29,
            days: 29,
        };
        assert_eq!(few.verdict, want);
        let enough = weekly(30, dec!(5), free());
        assert!(matches!(enough.verdict, Verdict::Better { .. }));
    }

    #[test]
    fn many_signals_of_a_few_days_are_too_few() {
        let names: Vec<String> = (0..40).map(|n| format!("S{n}")).collect();
        let entries: Vec<_> = names
            .iter()
            .map(|name| entry(name, 5, Answer::Enter))
            .collect();
        let share = |name: &String| {
            let index = Some(flat("^GSPC", 60, dec!(1)));
            prices(flat(name, 60, dec!(100)), index)
        };
        let score = of(&entries, names.iter().map(share).collect());
        let want = Verdict::TooFew {
            signals: 40,
            days: 1,
        };
        assert_eq!(score.verdict, want);
    }

    /// Forty shares with an ENTER for day `day(n)` that all trade again from day `opens(n)` on.
    fn after_a_pause(day: fn(i64) -> i64, opens: fn(i64) -> i64) -> Score {
        let names: Vec<String> = (0..40).map(|n| format!("S{n}")).collect();
        let of_share = |(n, name): (i64, &String)| {
            let signal = entry(name, day(n), Answer::Enter);
            let mut bars = flat(name, 120, dec!(100));
            bars.retain(|bar| {
                let at = bar.open_ts_ns / DAY_NS;
                at <= day(n) || at >= opens(n)
            });
            (signal, prices(bars, Some(flat("^GSPC", 120, dec!(1)))))
        };
        let (entries, shares): (Vec<_>, Vec<_>) = (0..).zip(&names).map(of_share).unzip();
        of(&entries, shares)
    }

    #[test]
    fn the_days_of_the_signals_count_and_not_those_of_the_first_trade() {
        // All of one day, but traded again on 20 different days.
        let one_day = after_a_pause(|_| 5, |n| 10 + n % 20);
        let few = Verdict::TooFew {
            signals: 40,
            days: 1,
        };
        assert_eq!(one_day.verdict, few);
        // Of ten days, and all traded again on the same one.
        let ten_days = after_a_pause(|n| 5 + n % 10, |_| 30);
        assert!(matches!(ten_days.verdict, Verdict::NotWorthTrading { .. }));
    }

    #[test]
    fn a_signal_saved_on_two_days_takes_one_day_from_the_ordinary_ones() {
        let ordinary = |entries: &[LogEntry]| {
            let bars = prices(flat("AAPL", 60, dec!(100)), None);
            of(entries, vec![bars]).ordinary.unwrap().count
        };
        let first = entry("AAPL", 5, Answer::Enter);
        let mut again = entry("AAPL", 6, Answer::Enter);
        again.since = first.since;
        let once = ordinary(std::slice::from_ref(&first));
        assert_eq!(ordinary(&[first, again]), once);
    }

    #[test]
    fn an_index_that_ends_too_early_is_not_compared() {
        // The share did not trade on day 25 and is sold on day 28. The index is known up to day 26.
        let mut bars = flat("AAPL", 40, dec!(100));
        bars.retain(|bar| !(25..28).contains(&(bar.open_ts_ns / DAY_NS)));
        let ending = |last| one(prices(bars.clone(), Some(flat("^GSPC", last, dec!(1)))));
        assert_eq!(done(&ending(26)).return_pct, 0.0);
        assert_eq!(done(&ending(26)).against_index, None);
        assert_eq!(done(&ending(28)).against_index, Some(0.0));
    }

    #[test]
    fn it_is_better_only_when_it_pays_the_costs() {
        // 0.2% each way.
        let costly = || CostModel {
            exchange_pct: dec!(0.2),
            ..free()
        };
        let numbers = |score: &Score| match score.verdict {
            Verdict::Better { points, cost } => (true, points, cost),
            Verdict::NotWorthTrading { points, cost } => (false, points, cost),
            ref other => panic!("{other:?}"),
        };
        for (gain, better) in [(dec!(0.3), false), (dec!(0.5), true), (dec!(-1), false)] {
            let (is_better, points, cost) = numbers(&weekly(30, gain, costly()));
            assert_eq!(is_better, better, "{gain}");
            assert!((points - gain.to_f64().unwrap()).abs() < 1e-6, "{points}");
            assert!((cost - 0.4).abs() < 1e-6, "{cost}");
        }
        let model = CostModel {
            slippage_bps: dec!(5),
            ..free()
        };
        let slipping = numbers(&weekly(30, dec!(1), model));
        assert!((slipping.2 - 0.1).abs() < 1e-6, "{slipping:?}");
    }

    #[test]
    fn without_an_index_there_is_no_verdict() {
        let entries: Vec<_> = (1..=30)
            .map(|n| entry("VOD.L", n * 2, Answer::Enter))
            .collect();
        let score = of(&entries, vec![prices(flat("VOD.L", 120, dec!(1)), None)]);
        assert_eq!(score.verdict, Verdict::NoIndex);
        assert_eq!(score.enter.unwrap().against_index, None);
    }

    #[test]
    fn an_index_that_starts_too_late_is_not_used() {
        let mut index = flat("^GSPC", 60, dec!(1));
        index.drain(..20);
        let outcome = one(prices(flat("AAPL", 60, dec!(100)), Some(index)));
        assert_eq!(done(&outcome).to_ns, 25 * DAY_NS + OPEN_NS);
        assert_eq!(done(&outcome).against_index, None);
    }
}
