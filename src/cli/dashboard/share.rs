//! One share: its price over time, with the user's own trades, dividends, splits and saved signals on it.
//!
//! Prices come from the vault at once, and then from the price source. Those are kept in memory only,
//! because looking at a page must not change a file.

use super::facts::Share;
use super::list::Later;
use crate::cli::exchange_time::local_date;
use crate::cli::signals::Rules;
use chrono::{Datelike, Days, Months, NaiveDate};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::BTreeMap;
use std::path::Path;
use stockwise_bus::hours::session_date;
use stockwise_engine::indicators::SmaState;
use stockwise_engine::insights::price;
use stockwise_engine::{Answer, LogEntry, PaperBackplane, SignalLog, extension};
use stockwise_tui::ChartTrade;
use stockwise_types::{Bar, Currency, InstrumentId, Side, Split};
use stockwise_vault::{SegmentKind, Vault};
use stockwise_venues::History;

/// Days of the average that the chart shows.
const AVERAGE_DAYS: usize = 200;
/// How many years of prices the page asks for.
pub(super) const YEARS: u32 = 10;
/// Days before them, so that the average is there from the first day.
pub(super) const LEAD_DAYS: i64 = 300;

/// How much of the past the chart shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Period {
    Month,
    HalfYear,
    #[default]
    Year,
    ThreeYears,
    FiveYears,
    All,
}

impl Period {
    pub(super) const EACH: [Self; 6] = [
        Self::Month,
        Self::HalfYear,
        Self::Year,
        Self::ThreeYears,
        Self::FiveYears,
        Self::All,
    ];

    /// As in an address.
    pub(super) const fn key(self) -> &'static str {
        match self {
            Self::Month => "1m",
            Self::HalfYear => "6m",
            Self::Year => "1y",
            Self::ThreeYears => "3y",
            Self::FiveYears => "5y",
            Self::All => "10y",
        }
    }

    /// As on its button, and for a screen reader.
    pub(super) const fn words(self) -> (&'static str, &'static str) {
        match self {
            Self::Month => ("1M", "1 month"),
            Self::HalfYear => ("6M", "6 months"),
            Self::Year => ("1Y", "1 year"),
            Self::ThreeYears => ("3Y", "3 years"),
            Self::FiveYears => ("5Y", "5 years"),
            Self::All => ("10Y", "10 years"),
        }
    }

    const fn months(self) -> u32 {
        match self {
            Self::Month => 1,
            Self::HalfYear => 6,
            Self::Year => 12,
            Self::ThreeYears => 36,
            Self::FiveYears => 60,
            Self::All => YEARS * 12,
        }
    }
}

/// What an address of a share asks for. Nothing else gets further than this.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct Asked {
    pub number: usize,
    pub period: Period,
    /// The rule whose signals are on the chart, by its place in the list.
    pub rule: Option<usize>,
}

impl Asked {
    /// From what follows the `?`. `None` unless every part is known and there once.
    pub(super) fn parse(query: &str) -> Option<Self> {
        let number = |text: &str| -> Option<usize> {
            let short = (1..=6).contains(&text.len());
            let digits = text.bytes().all(|b| b.is_ascii_digit());
            (short && digits).then(|| text.parse().ok())?
        };
        let (mut share, mut period, mut rule) = (None, None, None);
        for part in query.split('&') {
            let (name, value) = part.split_once('=')?;
            let again = match name {
                "n" => share.replace(number(value)?).is_some(),
                "period" => {
                    let chosen = Period::EACH.into_iter().find(|p| p.key() == value)?;
                    period.replace(chosen).is_some()
                }
                "rule" => rule.replace(number(value)?).is_some(),
                _ => return None,
            };
            if again {
                return None;
            }
        }
        Some(Self {
            number: share?,
            period: period.unwrap_or_default(),
            rule,
        })
    }

    /// The address of this view.
    pub(super) fn address(self) -> String {
        let rule = self.rule.map_or(String::new(), |n| format!("&rule={n}"));
        format!("share?n={}&period={}{rule}", self.number, self.period.key())
    }
}

/// What is known of the past of a share.
pub(super) type Past = Later<History>;

/// What the page is made from, besides the [`Share`] itself.
pub(super) struct Sources {
    /// Saved daily prices, or why they cannot be read.
    pub saved: Result<Vec<Bar>, String>,
    pub past: Past,
    /// Why the latest refresh of cached `past` failed, if it did.
    pub past_error: Option<String>,
    /// The imported trades of all shares.
    pub trades: Result<Vec<ChartTrade>, String>,
    pub signals: Result<Vec<LogEntry>, String>,
    pub notes: Result<Vec<Note>, String>,
}

/// A note on an order of the paper account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Note {
    pub id: InstrumentId,
    pub day: NaiveDate,
    pub text: String,
}

/// What happened on a day of the chart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum What {
    Buy,
    Sell,
    Enter,
    Exit,
    Dividend,
    Split,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Mark {
    pub day: NaiveDate,
    pub what: What,
    /// What the user paid or got; `None` for what is no trade.
    pub price: Option<Decimal>,
    /// How many shares were bought or sold; `None` for what is no trade.
    pub qty: Option<Decimal>,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Point {
    pub day: NaiveDate,
    pub close: Decimal,
    pub average: Option<f64>,
}

/// How many days one point stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    Day,
    Week,
    Month,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Chart {
    pub points: Vec<Point>,
    pub step: Step,
    pub marks: Vec<Mark>,
    /// The last point is a price of an unfinished day.
    pub open_day: bool,
    /// From the first point to the last, in percent.
    pub change_pct: Option<Decimal>,
}

/// What a rule said last of this share.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Said {
    pub title: String,
    pub answer: Answer,
    pub since: Option<NaiveDate>,
    /// The day of the check.
    pub day: NaiveDate,
    /// With a signal to buy: how many ATRs the close of that day was above the 50-day average.
    pub extension: Option<f64>,
}

/// Everything on the page of a share.
pub(super) struct Story {
    pub asked: Asked,
    pub share: Share,
    /// The share after this one in the list.
    pub next: Option<(usize, String)>,
    pub chart: Option<Chart>,
    /// More will come without being asked for.
    pub waiting: bool,
    /// What is missing, and why.
    pub missing: Vec<String>,
    /// As they were made, the newest first.
    pub trades: Vec<ChartTrade>,
    pub rules: Vec<Said>,
    pub notes: Vec<Note>,
}

pub(super) fn story(
    asked: Asked,
    shares: &[Share],
    from: Sources,
    today: NaiveDate,
) -> Option<Story> {
    let at = shares.iter().position(|s| s.number == asked.number)?;
    let share = shares[at].clone();
    let next = shares
        .get((at + 1) % shares.len())
        .filter(|s| s.id != share.id);
    let mut missing = Vec::new();
    let mut or_say = |what: &str, why: &str| missing.push(format!("{what}: {why}"));

    let saved = from.saved.unwrap_or_else(|why| {
        or_say("Your saved prices cannot be read", &why);
        Vec::new()
    });
    let waiting = matches!(from.past, Past::Asking);
    let refresh_error = from
        .past_error
        .filter(|_| matches!(from.past, Past::Known(_)));
    let (bars, past) = match from.past {
        Past::Known(past) if past.bars.is_empty() => (saved, None),
        Past::Known(past) => {
            let mut bars = past.bars.clone();
            bars.extend(past.unofficial.clone());
            (bars, Some(past))
        }
        Past::Asking => (saved, None),
        Past::Failed(why) => {
            or_say("No newer prices from the price source", &why);
            (saved, None)
        }
    };
    if let Some(why) = refresh_error {
        or_say("Could not refresh older prices", &why);
    }

    let mut trades = from.trades.unwrap_or_else(|why| {
        or_say("Your imported trades cannot be read", &why);
        Vec::new()
    });
    trades.retain(|t| t.instrument == share.id);
    trades.sort_by_key(|t| std::cmp::Reverse((t.day, t.at_ns)));
    if !trades.is_empty() && past.is_none() && !waiting {
        or_say(
            "Your trades are not on the chart",
            "it is not known whether the share was split since",
        );
    }

    let mut signals = from.signals.unwrap_or_else(|why| {
        or_say("Your saved signals cannot be read", &why);
        Vec::new()
    });
    // The names are made from the whole log, so that they are those of `signal list`.
    let all = std::mem::take(&mut signals);
    let names = Rules::of(&all);
    let (rules, by_rule) = said(&all, &names, &share.id, &bars);

    let mut notes = from.notes.unwrap_or_else(|why| {
        or_say("Your notes cannot be read", &why);
        Vec::new()
    });
    notes.retain(|n| n.id == share.id);

    let asked = Asked {
        rule: match asked.rule {
            Some(n) if n < rules.len() => Some(n),
            _ => (!rules.is_empty()).then_some(0),
        },
        ..asked
    };
    let mut marks = Vec::new();
    if let Some(past) = &past {
        marks.extend(own_marks(&trades, &past.splits, share.currency));
        marks.extend(events(&share.id, past, share.currency));
    }
    if let Some(entries) = asked.rule.and_then(|n| by_rule.get(n)) {
        marks.extend(signal_marks(entries, &rules[asked.rule.unwrap_or(0)].title));
    }
    let chart = chart(&share, &bars, marks, asked.period, today);
    Some(Story {
        next: next.map(|s| (s.number, s.symbol.clone())),
        asked,
        share,
        chart,
        waiting,
        missing,
        trades,
        rules,
        notes,
    })
}

/// The newest answer of each rule, and its entries for the share, the rule that was asked last first.
fn said<'a>(
    all: &'a [LogEntry],
    names: &Rules<'_>,
    id: &InstrumentId,
    bars: &[Bar],
) -> (Vec<Said>, Vec<Vec<&'a LogEntry>>) {
    let mut by_rule: Vec<Vec<&LogEntry>> = Vec::new();
    for entry in all.iter().filter(|e| e.instrument == *id) {
        let same = by_rule
            .iter_mut()
            .find(|rule| rule[0].settings_hash == entry.settings_hash);
        match same {
            Some(rule) => rule.push(entry),
            None => by_rule.push(vec![entry]),
        }
    }
    let newest = by_rule.iter().map(|rule| Said {
        title: names.title(rule[0]),
        answer: rule[0].answer.clone(),
        since: rule[0].since,
        day: rule[0].day,
        extension: extension_on(bars, rule[0]),
    });
    (newest.collect(), by_rule)
}

/// How far the price had run on the day of a signal to buy. `None` for other answers, and without the bar of that day.
fn extension_on(bars: &[Bar], entry: &LogEntry) -> Option<f64> {
    let day = |bar: &Bar| local_date(&bar.instrument, bar.open_ts_ns);
    let end = bars.iter().rposition(|bar| day(bar) == entry.day)?;
    extension(&bars[..=end]).filter(|_| entry.answer == Answer::Enter)
}

/// An order that waits is ENTER or EXIT on several days, since the same one. It is one signal.
fn signal_marks(entries: &[&LogEntry], title: &str) -> Vec<Mark> {
    let mut once: BTreeMap<(NaiveDate, &'static str), &LogEntry> = BTreeMap::new();
    for entry in entries {
        if matches!(entry.answer, Answer::Enter | Answer::Exit) {
            let day = entry.since.unwrap_or(entry.day);
            // The newest come first, so the oldest stays.
            once.insert((day, entry.answer.word()), entry);
        }
    }
    once.into_iter()
        .map(|((day, word), entry)| Mark {
            day,
            what: match entry.answer {
                Answer::Enter => What::Enter,
                _ => What::Exit,
            },
            // Its close was saved before any later split, so it stands on the line.
            price: None,
            qty: None,
            text: format!("{title} said {word}"),
        })
        .collect()
}

/// A day counted from 1970-01-01.
pub(super) fn date(day: i64) -> NaiveDate {
    let day = i32::try_from(day).ok();
    day.and_then(NaiveDate::from_epoch_days).unwrap_or_default()
}

pub(super) fn shown(amount: Decimal, currency: Option<Currency>) -> String {
    currency.map_or_else(|| amount.normalize().to_string(), |c| price(amount, c))
}

/// Verb and noun for a buy or sell mark.
pub(super) fn own_words(what: What, qty: Decimal) -> (&'static str, &'static str) {
    let done = if what == What::Buy { "bought" } else { "sold" };
    let shares = if qty == Decimal::ONE {
        "share"
    } else {
        "shares"
    };
    (done, shares)
}

fn own_marks(trades: &[ChartTrade], splits: &[Split], currency: Option<Currency>) -> Vec<Mark> {
    let marks = trades.iter().map(|trade| {
        let trade = trade.clone().in_new_shares(splits);
        let what = match trade.side {
            Side::Buy => What::Buy,
            Side::Sell => What::Sell,
        };
        let (done, shares) = own_words(what, trade.qty);
        Mark {
            day: date(trade.day),
            what,
            price: Some(trade.price),
            qty: Some(trade.qty),
            text: format!(
                "You {done} {} {shares} at {}",
                trade.qty.normalize(),
                shown(trade.price, currency)
            ),
        }
    });
    marks.collect()
}

fn events(id: &InstrumentId, past: &History, currency: Option<Currency>) -> Vec<Mark> {
    let dividends = past.dividends.iter().map(|d| Mark {
        day: session_date(id, d.ex_ns),
        what: What::Dividend,
        price: None,
        qty: None,
        text: format!("Dividend of {} a share", shown(d.amount, currency)),
    });
    let splits = past.splits.iter().map(|s| Mark {
        day: session_date(id, s.ex_ns),
        what: What::Split,
        price: None,
        qty: None,
        text: s.ratio.map_or_else(
            || "Split without a clear ratio".into(),
            |r| format!("Split or bonus issue, {r}. Older prices are in new shares"),
        ),
    });
    dividends.chain(splits).collect()
}

fn chart(
    share: &Share,
    bars: &[Bar],
    marks: Vec<Mark>,
    period: Period,
    today: NaiveDate,
) -> Option<Chart> {
    let mut days: BTreeMap<NaiveDate, Decimal> = bars
        .iter()
        .map(|bar| {
            (
                session_date(&share.id, bar.open_ts_ns),
                bar.close.as_decimal(),
            )
        })
        .collect();
    let mut average = SmaState::new(AVERAGE_DAYS);
    let averages: BTreeMap<NaiveDate, f64> = days
        .iter()
        .filter_map(|(day, close)| Some((*day, average.update(close.to_f64()?)?)))
        .collect();
    // The newest price stands at the end when its day has no close yet.
    let open_day = match (share.last.zip(share.made_on), days.keys().next_back()) {
        (Some((last, made_on)), Some(end)) if *end < made_on => {
            days.insert(made_on, last);
            true
        }
        _ => false,
    };
    let from = today.checked_sub_months(Months::new(period.months()))?;
    let all: Vec<Point> = days
        .range(from..)
        .map(|(day, close)| Point {
            day: *day,
            close: *close,
            average: averages.get(day).copied(),
        })
        .collect();
    let (first, last) = (all.first()?, all.last()?);
    if first.day == last.day {
        return None;
    }
    let change = last.close.checked_sub(first.close)?;
    let change_pct = change
        .checked_div(first.close)
        .and_then(|part| part.checked_mul(Decimal::ONE_HUNDRED));
    let marks = marks
        .into_iter()
        .filter(|m| (first.day..=last.day).contains(&m.day));
    let step = step_for(all.len());
    Some(Chart {
        marks: marks.collect(),
        points: thin(&all, step, |p| p.day),
        step,
        open_day,
        change_pct,
    })
}

/// So that a chart has at most some hundred points.
pub(super) const fn step_for(days: usize) -> Step {
    match days {
        ..=400 => Step::Day,
        401..=1_400 => Step::Week,
        _ => Step::Month,
    }
}

/// The last point of each week or month, and the first of all.
pub(super) fn thin<T: Copy>(all: &[T], step: Step, day: impl Fn(&T) -> NaiveDate) -> Vec<T> {
    let of = |point: &T| {
        let day = day(point);
        match step {
            Step::Day => day,
            Step::Week => day - Days::new(day.weekday().num_days_from_monday().into()),
            Step::Month => day.with_day(1).unwrap_or(day),
        }
    };
    let ends = all
        .iter()
        .enumerate()
        .filter(|(i, point)| *i == 0 || all.get(i + 1).is_none_or(|next| of(next) != of(point)));
    ends.map(|(_, point)| *point).collect()
}

/// The daily prices saved in the vault at `root`, which is not made for this.
pub(super) fn saved_bars(root: &Path, id: &InstrumentId) -> Result<Vec<Bar>, String> {
    if !root.join("catalog.db").exists() {
        return Ok(Vec::new());
    }
    let read = Vault::open(root).and_then(|v| v.read_undamaged(id, SegmentKind::Bars1d));
    read.map(|(bars, _)| bars).map_err(|err| err.to_string())
}

pub(super) fn saved_signals(path: &Path) -> Result<Vec<LogEntry>, String> {
    let log = SignalLog::open_existing(path).map_err(|err| err.to_string())?;
    log.map_or_else(|| Ok(Vec::new()), |log| log.entries())
        .map_err(|err| err.to_string())
}

/// The notes on the filled orders of the paper account, the newest first.
pub(super) fn saved_notes(path: &Path) -> Result<Vec<Note>, String> {
    let read = || {
        let Some(account) = PaperBackplane::open_read_only(path)? else {
            return Ok(Vec::new());
        };
        let mut notes = account.order_notes()?;
        let mut out = Vec::new();
        for fill in account.recent_fills(i64::MAX as usize)? {
            // An order that filled in parts has one note.
            let note = notes.remove(&fill.client_order_id).and_then(|n| n.note);
            out.extend(note.map(|text| Note {
                day: session_date(&fill.instrument, fill.ts_ns),
                id: fill.instrument,
                text,
            }));
        }
        Ok(out)
    };
    read().map_err(|err: stockwise_engine::EngineError| err.to_string())
}

#[cfg(test)]
#[path = "share_tests.rs"]
pub(crate) mod tests;
