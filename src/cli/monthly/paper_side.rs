//! What the paper strategies did. The account is only read.

use super::watch::{Days, Runs, day_of};
use super::{Kind, Part, Row, month_name, signed};
use crate::cli::pause::{Pause, Pauses};
use crate::cli::returns::show::{fund_note, long_day, so_far, yearly, yearly_note};
use crate::cli::returns::{self, FUND, FUND_NAME, Prices};
use anyhow::{Context, Result};
use chrono::{Datelike, NaiveDate};
use rust_decimal::{Decimal, RoundingStrategy};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use stockwise_engine::PaperBackplane;
use stockwise_engine::benchmark::{display_money, index_name, market_index, total_return_index};
use stockwise_engine::returns::{
    Charge, DatedTrade, LeftOut, Returns, ShareHistory, measure_set_aside, plain_name, settled,
};
use stockwise_engine::verdict::{Judged, Verdict};
use stockwise_types::{Currency, Fill, InstrumentId, Side};
use stockwise_venues::{MarketFeed, waiting};

/// How often the account is read again when another program writes it meanwhile.
const TRIES: usize = 3;
/// A strategy that was off on more than this share of the market days was not really tried.
const MOST_OFF_PCT: usize = 10;

/// The paper account and what `run` noted beside it.
#[derive(Debug, Clone, Default)]
pub(in crate::cli) struct PaperFacts {
    /// In the order in which they were booked. A late one can be of an earlier day.
    pub(super) fills: Vec<Fill>,
    pub(super) runs: Runs,
    /// When a strategy in `runs` was paused, by its name.
    pub(super) pauses: BTreeMap<String, Vec<Pause>>,
    /// Why that is not known.
    pub(super) pauses_unknown: Option<String>,
}

impl PaperFacts {
    pub(super) fn forget_lost_runs(&mut self) {
        let known: BTreeSet<&str> = self
            .fills
            .iter()
            .map(|f| f.client_order_id.as_str())
            .collect();
        self.runs.forget_lost(&known);
    }
}

/// Read the account at `account` and the notes beside it.
pub(in crate::cli) fn read(account: &Path) -> Result<PaperFacts> {
    let runs = Runs::read(account)?;
    let paused = Pauses::beside(account);
    let of = |name: String| Ok((name.clone(), paused.of(&name)?));
    let pauses: Result<BTreeMap<_, _>> = runs.names().into_iter().map(of).collect();
    let (pauses, pauses_unknown) = match pauses {
        Ok(pauses) => (pauses, None),
        Err(why) => (BTreeMap::new(), Some(format!("{why:#}"))),
    };
    let mut facts = PaperFacts {
        fills: fills(account)?,
        pauses,
        pauses_unknown,
        runs,
    };
    facts.forget_lost_runs();
    Ok(facts)
}

fn fills(account: &Path) -> Result<Vec<Fill>> {
    for _ in 0..TRIES {
        let Some(paper) = PaperBackplane::open_read_only(account)? else {
            return Ok(Vec::new());
        };
        let mut fills = paper.recent_fills(i64::MAX as usize)?;
        if paper.is_current() {
            fills.reverse();
            return Ok(fills);
        }
    }
    anyhow::bail!("another program is changing the paper account right now; try again")
}

/// Each pause of the strategy `name` that had begun by the day `until`, in a sentence.
fn paused_text(facts: &PaperFacts, name: &str, until: NaiveDate) -> Vec<String> {
    if let Some(why) = &facts.pauses_unknown {
        return vec![format!("It is not known whether it was paused: {why}.")];
    }
    let begun = facts.pauses.get(name).into_iter().flatten();
    let begun = begun.filter(|pause| day_of(pause.from_ns) <= until);
    begun
        .map(|pause| {
            let from = long_day(day_of(pause.from_ns));
            let end = pause.to_ns.map(day_of).filter(|end| *end <= until);
            match end {
                Some(end) => format!("It was paused from {from} to {}, so it bought nothing then.", long_day(end)),
                None => format!("It is paused since {from}, so it buys nothing. It still sells, unless it is a basket."),
            }
        })
        .collect()
}

/// The strategy that asked for the order `id`: `run-<time>-<name>-<number>`, or `-stop-<number>` for its stop.
/// A name in `known` can end in `-stop` itself.
pub(in crate::cli) fn strategy_of<'a>(id: &'a str, known: &BTreeSet<String>) -> Option<&'a str> {
    let (name, number) = waiting::strategy_order_id(id)?.rsplit_once('-')?;
    let numbered = !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit());
    let shorter = || name.strip_suffix("-stop").unwrap_or(name);
    numbered.then(|| {
        if known.contains(name) {
            name
        } else {
            shorter()
        }
    })
}

/// A verdict on a strategy needs it to be on. `days` are the market days it was on and off since it began, or
/// `None` when that is not known. `changed` says that its settings did.
pub(super) fn judged(judged: &Judged, days: Option<(usize, usize)>, changed: bool) -> Judged {
    // What is too early anyway keeps its own reason.
    if judged.verdict == Verdict::TooEarly {
        return judged.clone();
    }
    let why = match days {
        _ if changed => "Its settings changed, so this is more than one strategy.".to_string(),
        None => "Not known: on which days it was on.".to_string(),
        Some((on, off)) if off * 100 > (on + off) * MOST_OFF_PCT => format!(
            "It was off on {off} of {} market days, more than {MOST_OFF_PCT} in 100.",
            on + off
        ),
        Some(_) => return judged.clone(),
    };
    Judged {
        verdict: Verdict::TooEarly,
        why,
    }
}

/// The trades of one strategy in one currency.
struct Strategy {
    name: String,
    title: String,
    currency: Currency,
    trades: Vec<DatedTrade>,
    begun: NaiveDate,
    /// Shares of which it is not known whose they were.
    shared: Vec<LeftOut>,
}

/// The shares that the strategy `name` did not trade alone: somebody else sold them while it held some, or it sold
/// more than it had bought. The paper account keeps one position for everybody.
///
/// Quantities are counted in shares of today, so that a split is no sale.
fn shared<'a>(
    fills: impl IntoIterator<Item = &'a Fill>,
    known: &BTreeSet<String>,
    name: &str,
    histories: &BTreeMap<InstrumentId, ShareHistory>,
) -> Result<BTreeSet<InstrumentId>> {
    let mut held: BTreeMap<&InstrumentId, Decimal> = BTreeMap::new();
    let mut others: BTreeSet<&InstrumentId> = BTreeSet::new();
    let mut shared = BTreeSet::new();
    for fill in fills {
        let own = strategy_of(&fill.client_order_id, known) == Some(name);
        let now = held.entry(&fill.instrument).or_default();
        if own {
            let made = fill.fill_qty.as_decimal();
            let qty = match histories.get(&fill.instrument) {
                Some(history) => history.in_todays_shares(made, day_of(fill.ts_ns))?,
                None => made,
            };
            *now = settled(*now + fill.side.sign() * qty);
            if *now < Decimal::ZERO && others.contains(&fill.instrument) {
                shared.insert(fill.instrument.clone());
            }
        } else {
            others.insert(&fill.instrument);
            if fill.side == Side::Sell && *now > Decimal::ZERO {
                shared.insert(fill.instrument.clone());
            }
        }
    }
    Ok(shared)
}

/// Symbol and name of what a strategy is compared with.
fn index_for(trades: &[DatedTrade]) -> Option<(&'static str, &'static str)> {
    let ids: Vec<InstrumentId> = trades.iter().map(|t| t.instrument.clone()).collect();
    match market_index(&ids)? {
        "^NSEI" => Some((FUND, FUND_NAME)),
        other => {
            let symbol = total_return_index(other)?;
            Some((symbol, index_name(symbol)))
        }
    }
}

/// One part for each strategy that had begun by the end of the month. `end` is `None` for a month that is not
/// over: then it goes up to the last day with a price.
pub(super) async fn parts(
    feed: &dyn MarketFeed,
    facts: &PaperFacts,
    month: NaiveDate,
    end: Option<NaiveDate>,
    now_ns: i64,
) -> Result<(Vec<Part>, bool)> {
    let known = facts.runs.names();
    let until = end.unwrap_or_else(|| day_of(now_ns));
    let mut by_date: Vec<&Fill> = facts.fills.iter().collect();
    by_date.sort_by_key(|f| f.ts_ns);
    let mut groups: BTreeMap<(&str, String), Strategy> = BTreeMap::new();
    for fill in by_date.iter().copied() {
        let (Some(name), day) = (
            strategy_of(&fill.client_order_id, &known),
            day_of(fill.ts_ns),
        ) else {
            continue;
        };
        if day > until {
            continue;
        }
        let currency = fill.fee.currency;
        let group = groups
            .entry((name, currency.code().to_string()))
            .or_insert_with(|| Strategy {
                name: name.to_string(),
                title: name.to_string(),
                currency,
                trades: Vec::new(),
                begun: day,
                shared: Vec::new(),
            });
        group.begun = group.begun.min(day);
        group.trades.push(DatedTrade {
            instrument: fill.instrument.clone(),
            day,
            side: fill.side,
            qty: fill.fill_qty.as_decimal(),
            value: fill.notional(Decimal::ONE)?,
            charge: Charge::Known(fill.fee.amount),
        });
    }
    let names: Vec<&str> = groups.keys().map(|(name, _)| *name).collect();
    let mut strategies: Vec<Strategy> = groups
        .into_values()
        .map(|mut s| {
            if names.iter().filter(|n| **n == s.name).count() > 1 {
                s.title = format!("{} ({})", s.name, s.currency.code());
            }
            let first = facts.runs.first_day(&s.name, s.currency);
            s.begun = first.map_or(s.begun, |first| first.min(s.begun));
            s
        })
        .collect();

    let mut trades: Vec<DatedTrade> = strategies.iter().flat_map(|s| s.trades.clone()).collect();
    let wanted = !trades.is_empty();
    let mut prices = returns::load_all(feed, &mut trades, now_ns).await;
    if prices.histories.is_empty()
        && wanted
        && let Some(error) = prices.outage.take()
    {
        return Err(error).context("the prices for the paper strategies could not be loaded");
    }
    for s in &mut strategies {
        // By the account and by the calendar: where either one mixes them, nobody knows.
        let mut mixed = shared(&facts.fills, &known, &s.name, &prices.histories)?;
        mixed.extend(shared(
            by_date.iter().copied(),
            &known,
            &s.name,
            &prices.histories,
        )?);
        let own: BTreeSet<InstrumentId> = s.trades.iter().map(|t| t.instrument.clone()).collect();
        s.shared = own
                .intersection(&mixed)
                .map(|id| LeftOut {
                    share: plain_name(id),
                    why: "another strategy or an order of yours also traded it, and the paper account does not say \
                          whose shares were sold"
                        .into(),
                })
                .collect();
    }
    let mut indices: BTreeMap<&str, Option<ShareHistory>> = BTreeMap::new();
    let begun = strategies.iter().map(|s| s.begun).min();
    for strategy in &strategies {
        if let (Some((symbol, _)), Some(begun)) = (index_for(&strategy.trades), begun)
            && !indices.contains_key(symbol)
        {
            let index = returns::load_index(feed, symbol, begun, now_ns, &mut prices).await;
            indices.insert(symbol, index);
        }
    }

    let mut parts = Vec::new();
    for strategy in &mut strategies {
        let index = index_for(&strategy.trades);
        let history = index.and_then(|(symbol, _)| indices.get(symbol)?.as_ref());
        // Markets close at different times, so each strategy ends on the last day of its own.
        let own = strategy.trades.iter().map(|t| &t.instrument);
        let own = own.filter_map(|id| prices.histories.get(id));
        let last = own
            .chain(history)
            .filter_map(|h| h.prices.keys().next_back());
        let as_of = end.or(last.max().copied()).unwrap_or(until);
        let all = strategy.trades.len();
        strategy.trades.retain(|t| t.day <= as_of);
        let later = all - strategy.trades.len();
        if strategy.trades.is_empty() {
            let said = format!(
                "Its first trade is newer than {}, and there is no closing price since.",
                long_day(as_of)
            );
            parts.push(Part::empty(Kind::Paper, strategy.title.clone(), said));
            continue;
        }
        let when = When {
            month,
            as_of,
            over: end.is_some(),
            later,
        };
        parts.push(part(strategy, &prices, index.zip(history), facts, &when)?);
    }
    for name in &known {
        let runs = facts.runs.runs.iter().filter(|r| r.name == *name);
        let began = runs.map(|r| r.started).min().filter(|day| *day <= until);
        if let Some(began) = began.filter(|_| strategies.iter().all(|s| s.name != *name)) {
            let mut said = vec![format!("On since {}, with no trade yet.", long_day(began))];
            said.extend(paused_text(facts, name, until));
            let said = said.join(" ");
            parts.push(Part::empty(Kind::Paper, name.clone(), said));
        }
    }
    parts.sort_by(|a, b| a.title.cmp(&b.title));
    Ok((parts, prices.outage.is_some()))
}

type Index<'a> = ((&'static str, &'static str), &'a ShareHistory);

/// The time a part is about.
struct When {
    month: NaiveDate,
    as_of: NaiveDate,
    over: bool,
    /// Trades after `as_of`.
    later: usize,
}

fn part(
    strategy: &Strategy,
    prices: &Prices,
    index: Option<Index<'_>>,
    facts: &PaperFacts,
    when: &When,
) -> Result<Part> {
    let runs = &facts.runs;
    let as_of = when.as_of;
    let mut own: BTreeMap<InstrumentId, NaiveDate> = BTreeMap::new();
    for trade in &strategy.trades {
        let first = own.entry(trade.instrument.clone()).or_insert(trade.day);
        *first = trade.day.min(*first);
    }
    let names: BTreeSet<String> = own.keys().map(plain_name).collect();
    let unpriced = prices.left_out.iter().filter(|l| names.contains(&l.share));
    let left_out: Vec<LeftOut> = unpriced.chain(&strategy.shared).cloned().collect();
    let usable = |t: &&DatedTrade| {
        let name = plain_name(&t.instrument);
        left_out.iter().all(|l| l.share != name)
    };
    let priced: Vec<DatedTrade> = strategy.trades.iter().filter(usable).cloned().collect();
    let history = index.map(|(_, history)| history);
    let r = measure_set_aside(
        &priced,
        &prices.histories,
        history,
        left_out,
        strategy.begun,
        as_of,
    )?;

    let calendar: BTreeSet<NaiveDate> = match history {
        Some(index) => index.prices.keys().copied().collect(),
        // Without an index, the days on which one of its shares has a price.
        None => {
            let shares = own.keys().filter_map(|id| prices.histories.get(id));
            shares.flat_map(|h| h.prices.keys().copied()).collect()
        }
    };
    let of = (strategy.name.as_str(), strategy.currency);
    // A share that was halted, or that has no history here, is judged by the calendar alone.
    let priced = |id: &InstrumentId, day| {
        let history = prices.histories.get(id);
        history.is_none_or(|h| {
            // Its prices were loaded from shortly before its first trade.
            let loaded = h.prices.keys().next().is_some_and(|first| *first <= day);
            !loaded || h.prices.contains_key(&day)
        })
    };
    let days = runs.days(of, &own, &calendar, priced, as_of);
    let changed = runs.changed(of.0, of.1);
    let counted = days
        .as_ref()
        .map(|d| (d.all.len() - d.off.len(), d.off.len()));
    let judged = judged(&r.verdict, counted, changed);
    let mut unsure: Vec<String> = r
        .left_out
        .iter()
        .map(|l| format!("{} is not in these numbers: {}", l.share, l.why))
        .collect();
    unsure.extend(paused_text(facts, &strategy.name, as_of));
    unsure.extend(days_note(days.as_ref(), when));
    if changed {
        unsure.push(
            "Its settings changed since it began. These numbers are of all of them together. A new name for changed \
             settings keeps them apart."
                .into(),
        );
    }
    if when.later > 0 {
        let (s, are) = if when.later == 1 {
            ("", "is")
        } else {
            ("s", "are")
        };
        unsure.push(format!(
            "{} trade{s} after {} {are} not counted yet, because there is no closing price.",
            when.later,
            long_day(as_of)
        ));
    }
    if !r.is_unknown() {
        unsure.extend(yearly_note("this strategy", &r.yearly));
    }
    if index.is_none() {
        unsure.push(match index_for(&strategy.trades) {
            Some((symbol, _)) => format!("No comparison: the prices of {symbol} are not known."),
            None => "No comparison: there is no index for these symbols.".into(),
        });
    }
    unsure.extend(r.notes.iter().cloned());
    let of_index = index.map(|((symbol, _), _)| symbol);
    let named = |of: &str| names.contains(of) || of_index == Some(of);
    let notes = prices.notes.iter().filter(|(of, _)| named(of));
    unsure.extend(notes.map(|(_, note)| note.clone()));

    let mut about = vec![
        "Paper trades are simulated. A paper strategy is judged on its own money from its first day: the most that its \
         trades had in at one time. The index gets the same money that day and keeps it."
            .to_string(),
        "Dividends are added to paper results here. The paper account itself does not book them.".to_string(),
    ];
    if let Some(((symbol, name), _)) = index {
        about.push(if symbol == FUND {
            fund_note()
        } else {
            format!("{name} ({symbol}) has the dividends in it and no costs.")
        });
    }
    let off_now = days.as_ref().map(|d| in_month(&d.off, when.month));
    let own = |amount| (!r.is_unknown()).then(|| exact(amount));
    let json = json!({
        "money": "paper",
        "strategy": strategy.name,
        "currency": strategy.currency.code(),
        "from": r.first_day,
        "to": r.as_of,
        "set_aside": r.set_aside.map(exact),
        "profit": own(r.profit),
        "dividends_received": own(r.dividends),
        "charges": own(r.charges),
        "trades": r.trades,
        "yearly": r.yearly,
        "month": super::month_json(&r, when.month),
        "index": r.index.as_ref().zip(index).map(|(i, ((symbol, name), _))| json!({
            "symbol": symbol,
            "name": name,
            "profit": exact(i.profit),
            "yearly": i.yearly,
        })),
        "verdict": judged,
        "days_on": counted.map(|(on, _)| on),
        "days_off_since_start": counted.map(|(_, off)| off),
        "days_off": off_now,
        "left_out": r.left_out,
        "notes": unsure,
    });
    let index_label = index.map(|((_, name), _)| name.to_string());
    let who = format!("`{}`", strategy.name);
    Ok(Part {
        kind: Kind::Paper,
        title: strategy.title.clone(),
        empty: None,
        rows: rows(&r, strategy.currency, when),
        so_far: so_far(
            &r,
            &who,
            &format!("the {}", index_label.as_deref().unwrap_or("index")),
            strategy.currency,
        ),
        index: index_label,
        verdict: judged.verdict,
        why: judged.why,
        unsure,
        about,
        json,
    })
}

pub(super) fn exact(amount: Decimal) -> String {
    let mut rounded = amount.round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero);
    rounded.rescale(2);
    rounded.to_string()
}

fn rows(r: &Returns, currency: Currency, when: &When) -> Vec<Row> {
    let mut rows = super::rows(r, currency, when.month, when.over);
    if let Some(money) = r.set_aside {
        let money = display_money(money, currency);
        rows.push(Row {
            label: format!("Its money, {}", currency.code()),
            index: r.index.as_ref().map_or_else(String::new, |_| money.clone()),
            own: money,
        });
    }
    rows
}

/// The days of `days` in `month`.
fn in_month(days: &BTreeSet<NaiveDate>, month: NaiveDate) -> Vec<NaiveDate> {
    let same = |d: &NaiveDate| (d.year(), d.month()) == (month.year(), month.month());
    days.iter().copied().filter(same).collect()
}

/// Says on which days of the month the strategy was off.
fn days_note(days: Option<&Days>, when: &When) -> Option<String> {
    const SHOWN: usize = 5;
    let Some(days) = days else {
        return Some("It is not known on which days it was on since its first trade.".into());
    };
    let off = in_month(&days.off, when.month);
    if off.is_empty() {
        return None;
    }
    let shown: Vec<String> = off.iter().take(SHOWN).map(ToString::to_string).collect();
    let more = match off.len().saturating_sub(SHOWN) {
        0 => String::new(),
        more => format!(" and {more} more"),
    };
    Some(format!(
        "It was off on {} of {} market days in {}: {}{more}. It decides nothing on such a day.",
        off.len(),
        in_month(&days.all, when.month).len(),
        month_name(when.month, when.over),
        shown.join(", ")
    ))
}

/// How much more or less, with its sign.
pub(super) fn change(amount: Decimal, currency: Currency) -> String {
    signed(amount, &display_money(amount.abs(), currency))
}

pub(super) fn yearly_row(r: &Returns) -> Row {
    Row {
        label: "Yearly return".into(),
        own: yearly(&r.yearly),
        index: r
            .index
            .as_ref()
            .map_or_else(String::new, |i| yearly(&i.yearly)),
    }
}
