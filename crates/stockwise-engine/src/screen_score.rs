//! Whether the ranking of a screen was any good: did the symbols with a high rank do better than the rest of the same
//! list?
//!
//! Each choice ranks the symbols that passed. They are cut into groups of the same size, the best first, and every
//! group is held until the choice after it: bought at the first open after the choice, sold at the first open after the
//! next one. Beside them stands the whole list in equal parts. Charges count for the part of a group that is new.
//!
//! Nothing here knows whether a ranking will work. It says what it did, and whether that is more than luck explains.

use crate::calendar::trading_day;
use crate::error::EngineError;
use crate::periods::has_coins_and_shares;
use crate::rebalance::Every;
use crate::replay::return_moments;
use crate::rules::Screen;
use crate::screen_log::SavedScreen;
use crate::signal_score::SharePrices;
use crate::stats::deflated_sharpe;
use crate::toml_strategy::TomlStrategySpec;
use crate::validation::cpcv_pbo;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::{BTreeMap, BTreeSet};
use stockwise_bus::holidays::exchange_date;
use stockwise_types::{Bar, Currency, InstrumentId, MarketEvent};

/// Fewer finished periods than this are too few to conclude anything.
pub const MIN_PERIODS: usize = 24;
/// Fewer symbols than this that pass are too few to cut into groups.
pub const MIN_SYMBOLS: usize = 15;
/// From so many on there are five groups instead of three.
const MANY_SYMBOLS: usize = 50;
/// How sure the verdict has to be.
pub const NEEDED: f64 = 0.95;
/// A symbol without a price for more days is not chosen.
const LIVE_DAYS: i64 = 7;
const DAY_NS: i64 = 86_400 * 1_000_000_000;
/// Parts of the time for the check of nearby settings.
const PBO_GROUPS: usize = 8;
/// How many symbols may make half of a result before the reader is told.
const FEW: usize = 3;

/// One choice.
#[derive(Debug, Clone, PartialEq)]
pub struct Ranking {
    /// When it was made. It can be acted on from the next open.
    pub decided_ns: i64,
    /// Every symbol of the list that had a price, with its rank if it passed.
    pub symbols: Vec<(InstrumentId, Option<f64>)>,
}

impl Ranking {
    /// Those that passed, the best first.
    fn passed(&self) -> Vec<&InstrumentId> {
        let passed = self
            .symbols
            .iter()
            .filter_map(|(id, rank)| Some(((*rank)?, id)));
        let mut passed: Vec<(f64, &InstrumentId)> = passed.collect();
        crate::rebalance::by_rank(&mut passed);
        passed.into_iter().map(|(_, id)| id).collect()
    }
}

/// How a group did in all periods. Percentages are for one period.
#[derive(Debug, Clone, PartialEq)]
pub struct GroupRecord {
    /// Average number of symbols.
    pub symbols: f64,
    /// Average change with dividends, before charges.
    pub average_pct: f64,
    /// The same after charges.
    pub after_costs_pct: f64,
    /// Periods in which it did better than the whole list, after charges.
    pub ahead: usize,
}

/// What the record says.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RankVerdict {
    /// Too few periods or symbols.
    TooFew,
    /// The best group was not ahead, or not by more than luck explains.
    NoProof,
    /// The best group was ahead by more than luck easily explains.
    Ahead,
}

/// Whether the symbols with a high rank did better.
#[derive(Debug, Clone, PartialEq)]
pub struct RankRecord {
    /// Finished periods with enough symbols.
    pub periods: usize,
    /// The first and the last moment of them.
    pub span_ns: Option<(i64, i64)>,
    /// Finished periods that were left out, because too few symbols passed.
    pub too_small: usize,
    /// The best group first.
    pub groups: Vec<GroupRecord>,
    /// The whole list in equal parts.
    pub list: Option<GroupRecord>,
    /// How many points the best group was ahead of the list in a period, after charges.
    pub points: Option<f64>,
    /// How many settings this is the result of: these, nearby ones, and others that the user tried on the list.
    pub tries: usize,
    /// The chance that the lead is more than the luckiest of so many tries has without skill.
    pub confidence: Option<f64>,
    /// How often the best of the nearby settings was no better than the middle one in the other part of the time.
    pub overfit: Option<f64>,
    /// The symbols of the best group, and in how many periods each was in it.
    pub best: BTreeMap<InstrumentId, usize>,
    /// Symbols that lost their prices while a group had them. Their last price counts.
    pub gone: BTreeSet<InstrumentId>,
    /// The few symbols that made more than half of the lead, if there are such.
    pub few: Vec<InstrumentId>,
    pub verdict: RankVerdict,
}

/// The day of each period of `every` from `from_ns` on on which a basket of these symbols chooses: the first one with a price
/// of every symbol that traded in the days before. So a list with shares and coins waits for the shares.
fn choice_days(
    every: Every,
    prices: &BTreeMap<InstrumentId, SharePrices>,
    from_ns: i64,
) -> Vec<i64> {
    let of_share = |(id, share): (&InstrumentId, &SharePrices)| -> Vec<i64> {
        let days = share.bars.iter().map(|bar| trading_day(id, bar.open_ts_ns));
        days.collect()
    };
    let traded: Vec<Vec<i64>> = prices.iter().map(of_share).collect();
    let days: BTreeSet<i64> = traded.iter().flatten().copied().collect();
    let from = (prices.iter())
        .flat_map(|(id, share)| share.bars.iter().map(move |bar| (id, bar)))
        .filter(|(_, bar)| bar.open_ts_ns >= from_ns)
        .map(|(id, bar)| trading_day(id, bar.open_ts_ns))
        .min();
    let mixed = has_coins_and_shares(prices.keys());
    // How many days of each symbol are over.
    let mut over = vec![0_usize; traded.len()];
    let (mut chosen, mut last) = (Vec::new(), None);
    for day in days {
        let is_live = |n: usize| {
            let before = over[n].checked_sub(1).map(|at| traded[n][at]);
            before.is_some_and(|before| day - before <= LIVE_DAYS)
        };
        let live: Vec<bool> = (0..traded.len()).map(is_live).collect();
        let nobody = !live.contains(&true);
        let (mut complete, mut only_coins) = (true, true);
        for (n, id) in prices.keys().enumerate() {
            let trades = traded[n].get(over[n]) == Some(&day);
            if nobody || live[n] {
                complete &= trades;
                only_coins &= id.is_crypto_pair();
            }
            while traded[n].get(over[n]) == Some(&day) {
                over[n] += 1;
            }
        }
        let too_early = from.is_none_or(|from| day < from);
        if too_early || !complete || (mixed && only_coins && chosen.is_empty()) {
            continue;
        }
        let period = every.period(day);
        if last.replace(period) != Some(period) {
            chosen.push(day);
        }
    }
    chosen
}

/// The choices that `spec` would have made from `from_ns` on, one in each period. `prices` have earlier bars too, which get the
/// averages ready.
pub fn past_rankings(
    spec: &TomlStrategySpec,
    prices: &BTreeMap<InstrumentId, SharePrices>,
    from_ns: i64,
) -> Result<Vec<Ranking>, EngineError> {
    let Some(every) = spec.every else {
        return Err(EngineError::InvalidStrategySpec(
            "a ranking needs `every`".into(),
        ));
    };
    let days = choice_days(every, prices, from_ns);
    let text = spec.rule_text();
    let references = spec.known_references()?;
    spec.check_figures()?;
    /// What one symbol was worth to the rule on one day.
    struct Seen<'a> {
        id: &'a InstrumentId,
        end_ns: i64,
        passes: bool,
        parts: Option<Vec<f64>>,
    }
    let mut seen: Vec<Vec<Seen<'_>>> = days.iter().map(|_| Vec::new()).collect();
    for (id, share) in prices {
        let mut screen = Screen::new(&text, references)?;
        let mut bars = share.bars.iter().peekable();
        let mut last: Option<&Bar> = None;
        for (n, day) in days.iter().enumerate() {
            while let Some(bar) = bars.next_if(|bar| trading_day(id, bar.open_ts_ns) <= *day) {
                screen.update(&MarketEvent::Bar(bar.clone()));
                last = Some(bar);
            }
            let Some(bar) = last.filter(|bar| day - trading_day(id, bar.open_ts_ns) <= LIVE_DAYS)
            else {
                continue;
            };
            seen[n].push(Seen {
                id,
                end_ns: bar.close_ts_ns,
                passes: screen.passes(&bar.instrument),
                parts: screen.parts(&bar.instrument),
            });
        }
    }
    let rankings = seen.into_iter().filter_map(|seen| {
        let decided_ns = seen.iter().map(|one| one.end_ns).max()?;
        let parts = seen
            .iter()
            .map(|one| one.parts.clone().filter(|_| one.passes))
            .collect::<Vec<_>>();
        let ranks = spec.ranks(&parts);
        let symbols = seen
            .iter()
            .zip(ranks)
            .map(|(one, rank)| (one.id.clone(), rank));
        Some(Ranking {
            decided_ns,
            symbols: symbols.collect(),
        })
    });
    Ok(rankings.collect())
}

/// The day on which `screen` was made, at the exchange of its shares. Its prices can be from the day before.
fn made_on(screen: &SavedScreen) -> i64 {
    let ids = || screen.rows.iter().map(|row| &row.symbol);
    let share = ids().find(|id| !id.is_crypto_pair());
    share.or_else(|| ids().next()).map_or_else(
        || i64::from(screen.day.to_epoch_days()),
        |id| i64::from(exchange_date(id, screen.made_at_ns).to_epoch_days()),
    )
}

/// The choices in `saved` screens of one rule and list: the first one made in each period of `every`.
#[must_use]
pub fn saved_rankings(saved: &[&SavedScreen], every: Every) -> Vec<Ranking> {
    let mut saved = saved.to_vec();
    saved.sort_by_key(|screen| screen.made_at_ns);
    let mut last = None;
    saved.retain(|screen| {
        let period = every.period(made_on(screen));
        last.replace(period) != Some(period)
    });
    let ranking = |screen: &&SavedScreen| Ranking {
        decided_ns: screen.made_at_ns,
        symbols: (screen.rows.iter())
            .filter(|row| row.close.is_some())
            .map(|row| (row.symbol.clone(), row.rank.filter(|_| row.status.passed())))
            .collect(),
    };
    saved.iter().map(ranking).collect()
}

/// A symbol held for one period.
#[derive(Debug, Clone, Copy)]
struct Held {
    change_pct: f64,
    /// Of buying and selling it, in percent.
    cost_pct: f64,
    gone: bool,
}

/// Whether the period that began with `now` and ended with a choice at `end_ns` is over: each of its symbols could be sold
/// since then, or has had no price for so long that nobody waits for it any more. The choice of the newest day ends nothing
/// yet, and a coin that trades on a Saturday says nothing about shares.
fn is_over(now: &Ranking, end_ns: i64, prices: &BTreeMap<InstrumentId, SharePrices>) -> bool {
    let last = |share: &SharePrices| share.bars.last().map(|bar| bar.open_ts_ns);
    let Some(newest) = prices.values().filter_map(last).max() else {
        return false;
    };
    let held = now.symbols.iter().filter_map(|(id, _)| prices.get(id));
    held.filter_map(last)
        .all(|last| last > end_ns || newest - last > LIVE_DAYS * DAY_NS)
}

/// What came of holding `share` from the first open after `from_ns` to the first one after `to_ns`.
fn held(share: &SharePrices, currency: Currency, from_ns: i64, to_ns: i64) -> Option<Held> {
    let after = |ns: i64| share.bars.partition_point(|bar| bar.open_ts_ns <= ns);
    let (first, last) = (after(from_ns), after(to_ns));
    let bought = share.bars.get(first)?;
    let (end_ns, price, gone) = match share.bars.get(last) {
        // It did not trade in between.
        Some(_) if last == first => return None,
        Some(bar) => (bar.open_ts_ns, bar.open, false),
        // Nobody could sell it later, so its last price is what is left.
        None => {
            let bar = share.bars.last()?;
            (bar.close_ts_ns, bar.close, true)
        }
    };
    let paid = share
        .dividends
        .iter()
        .filter(|d| bought.open_ts_ns < d.ex_ns && d.ex_ns <= end_ns);
    let paid = paid.fold(Decimal::ZERO, |sum, d| sum.saturating_add(d.amount));
    let open = bought.open.as_decimal();
    let change = price
        .as_decimal()
        .checked_add(paid)?
        .checked_sub(open)?
        .checked_div(open)?;
    Some(Held {
        change_pct: change.to_f64()? * 100.0,
        cost_pct: share
            .round_trip_pct(bought.open_ts_ns, currency)
            .unwrap_or(0.0),
        gone,
    })
}

fn mean(values: impl Iterator<Item = f64>) -> Option<f64> {
    let (sum, count) = values.fold((0.0, 0_u32), |(sum, n), value| (sum + value, n + 1));
    (count > 0).then(|| sum / f64::from(count))
}

/// One group over all periods.
#[derive(Default)]
struct Series {
    gross: Vec<f64>,
    net: Vec<f64>,
    sizes: Vec<f64>,
    members: BTreeSet<InstrumentId>,
}

impl Series {
    /// Hold `ids` for one more period. What was not held before has to be bought, and as much was sold for it.
    fn hold(&mut self, ids: &[&InstrumentId], period: &BTreeMap<&InstrumentId, Held>) {
        let all = || ids.iter().filter_map(|id| Some((*id, period.get(*id)?)));
        let gross = mean(all().map(|(_, held)| held.change_pct)).unwrap_or(0.0);
        let new = |(id, held): (&InstrumentId, &Held)| {
            if self.members.contains(id) {
                0.0
            } else {
                held.cost_pct
            }
        };
        let cost = mean(all().map(new)).unwrap_or(0.0);
        self.gross.push(gross);
        self.net.push(gross - cost);
        self.sizes.push(all().count() as f64);
        self.members = all().map(|(id, _)| id.clone()).collect();
    }

    fn record(&self, list: &Self) -> Option<GroupRecord> {
        let ahead = self
            .net
            .iter()
            .zip(&list.net)
            .filter(|(own, list)| own > list);
        Some(GroupRecord {
            symbols: mean(self.sizes.iter().copied())?,
            average_pct: mean(self.gross.iter().copied())?,
            after_costs_pct: mean(self.net.iter().copied())?,
            ahead: ahead.count(),
        })
    }
}

/// Everything that one set of choices did.
struct Run {
    groups: Vec<Series>,
    list: Series,
    /// When each counted period began and ended.
    spans: Vec<(i64, i64)>,
    too_small: usize,
    gone: BTreeSet<InstrumentId>,
    /// What each symbol added to the lead of the best group, in points.
    added: BTreeMap<InstrumentId, f64>,
    best: BTreeMap<InstrumentId, usize>,
}

impl Run {
    fn of(
        rankings: &[Ranking],
        prices: &BTreeMap<InstrumentId, SharePrices>,
        currency: Currency,
    ) -> Self {
        let mut counts: Vec<usize> = rankings
            .iter()
            .map(|r| r.passed().len())
            .filter(|n| *n > 0)
            .collect();
        counts.sort_unstable();
        let usual = counts.get(counts.len() / 2).copied().unwrap_or_default();
        let groups = if usual >= MANY_SYMBOLS { 5 } else { 3 };
        let mut run = Self {
            groups: (0..groups).map(|_| Series::default()).collect(),
            list: Series::default(),
            spans: Vec::new(),
            too_small: 0,
            gone: BTreeSet::new(),
            added: BTreeMap::new(),
            best: BTreeMap::new(),
        };
        for pair in rankings.windows(2) {
            let [now, next] = pair else { continue };
            if !is_over(now, next.decided_ns, prices) {
                continue;
            }
            let change = |id: &InstrumentId| {
                held(prices.get(id)?, currency, now.decided_ns, next.decided_ns)
            };
            let symbols = now
                .symbols
                .iter()
                .filter_map(|(id, _)| Some((id, change(id)?)));
            let period: BTreeMap<&InstrumentId, Held> = symbols.collect();
            let mut passed = now.passed();
            passed.retain(|id| period.contains_key(id));
            if passed.len() < MIN_SYMBOLS.max(groups * MIN_SYMBOLS / 3) {
                run.too_small += 1;
                continue;
            }
            let all: Vec<&InstrumentId> = period.keys().copied().collect();
            run.list.hold(&all, &period);
            let of_list = run.list.gross.last().copied().unwrap_or_default();
            for (n, group) in run.groups.iter_mut().enumerate() {
                let cut = |n: usize| n * passed.len() / groups;
                let ids = &passed[cut(n)..cut(n + 1)];
                group.hold(ids, &period);
                for id in ids {
                    let held = period[id];
                    if held.gone {
                        run.gone.insert((*id).clone());
                    }
                    if n == 0 {
                        let added = (held.change_pct - of_list) / ids.len() as f64;
                        *run.added.entry((*id).clone()).or_default() += added;
                        *run.best.entry((*id).clone()).or_default() += 1;
                    }
                }
            }
            run.spans.push((now.decided_ns, next.decided_ns));
        }
        run
    }

    /// How far the best group was ahead of the list in each period, after charges.
    fn lead(&self) -> Vec<f64> {
        let best = self.groups.first().map_or(&[][..], |group| &group.net);
        best.iter()
            .zip(&self.list.net)
            .map(|(best, list)| best - list)
            .collect()
    }

    /// The few symbols without which at least half of the lead is gone.
    fn few(&self) -> Vec<InstrumentId> {
        let total: f64 = self.added.values().sum();
        let mut added: Vec<(&InstrumentId, f64)> =
            self.added.iter().map(|(id, a)| (id, *a)).collect();
        added.sort_by(|a, b| b.1.total_cmp(&a.1));
        let most: Vec<_> = added.into_iter().take(FEW).collect();
        let theirs: f64 = most.iter().map(|(_, added)| added).sum();
        if total > 0.0 && theirs >= total / 2.0 && self.added.len() > 2 * FEW {
            most.into_iter().map(|(id, _)| id.clone()).collect()
        } else {
            Vec::new()
        }
    }
}

/// Judge `rankings`. `nearby` are the choices that similar settings would have made, and `others` how many other
/// settings the user tried on this list: the more there are, the better the best one looks by luck.
#[must_use]
pub fn rank_record(
    rankings: &[Ranking],
    nearby: &[Vec<Ranking>],
    others: usize,
    prices: &BTreeMap<InstrumentId, SharePrices>,
    currency: Currency,
) -> RankRecord {
    let run = Run::of(rankings, prices, currency);
    let lead = run.lead();
    let periods = lead.len();
    let mut leads = vec![lead];
    // Only results of the same periods can be put side by side. A setting with too few symbols in one month has others.
    leads.extend(
        nearby
            .iter()
            .map(|one| Run::of(one, prices, currency))
            .filter(|one| one.spans == run.spans)
            .map(|one| one.lead()),
    );
    let tries = 1 + nearby.len() + others;
    let moments: Vec<_> = leads.iter().map(|lead| return_moments(lead)).collect();
    let ratios: Vec<f64> = moments
        .iter()
        .map(|m| m.as_ref().map_or(0.0, |m| m.sharpe))
        .collect();
    let middle = ratios.iter().sum::<f64>() / ratios.len() as f64;
    let spread = if let [_] = ratios[..] {
        // Nothing shows how far apart the results of the other tries are. Those of settings without any skill differ by about
        // this much, by luck alone.
        1.0 / periods.saturating_sub(1).max(1) as f64
    } else {
        ratios.iter().map(|r| (r - middle).powi(2)).sum::<f64>() / (ratios.len() - 1) as f64
    };
    let own = moments[0].as_ref();
    let confidence =
        own.and_then(|m| deflated_sharpe(m.sharpe, spread.sqrt(), tries, periods, m.skew, m.kurt));
    let points = mean(leads[0].iter().copied());
    let verdict = if periods < MIN_PERIODS {
        RankVerdict::TooFew
    } else if points.is_some_and(|points| points > 0.0) && confidence.is_some_and(|c| c >= NEEDED) {
        RankVerdict::Ahead
    } else {
        RankVerdict::NoProof
    };
    RankRecord {
        periods,
        span_ns: (run.spans.first().zip(run.spans.last())).map(|(first, last)| (first.0, last.1)),
        too_small: run.too_small,
        groups: run
            .groups
            .iter()
            .filter_map(|group| group.record(&run.list))
            .collect(),
        list: run.list.record(&run.list),
        points,
        tries,
        confidence: confidence.filter(|_| periods >= MIN_PERIODS),
        overfit: (leads.len() > 1 && periods >= MIN_PERIODS)
            .then(|| cpcv_pbo(&leads, PBO_GROUPS).map(|found| found.pbo))
            .flatten(),
        few: run.few(),
        best: run.best,
        gone: run.gone,
        verdict,
    }
}
