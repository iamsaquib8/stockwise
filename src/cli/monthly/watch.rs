//! On which days a paper strategy was on, from the files that `run` and `run --once` keep beside the paper account.

use crate::cli::run_days;
use crate::cli::run_log::{self, Past, Settings};
use anyhow::Result;
use chrono::{DateTime, NaiveDate};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use stockwise_types::{Currency, InstrumentId};
use stockwise_venues::TimeFrame;

type DaySet = BTreeSet<NaiveDate>;

/// The UTC day of a time. The sessions in India and the United States each lie within one.
pub(super) fn day_of(ts_ns: i64) -> NaiveDate {
    DateTime::from_timestamp_nanos(ts_ns).date_naive()
}

/// The UTC days from one time to another.
fn days_between(from_ns: i64, to_ns: i64) -> impl Iterator<Item = NaiveDate> {
    let last = day_of(to_ns);
    day_of(from_ns)
        .iter_days()
        .take_while(move |day| *day <= last)
}

/// One start of `run`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Run {
    pub(super) name: String,
    pub(super) started: NaiveDate,
    /// All that makes two starts the same strategy, besides the name and the shares.
    pub(super) settings: String,
    pub(super) shares: BTreeSet<InstrumentId>,
    /// Days on whose bars it could trade, for each share. One bar of a day is enough, and a weekly bar has
    /// all days of its week.
    pub(super) on: BTreeMap<InstrumentId, DaySet>,
    /// Ids of its orders that filled.
    pub(super) filled: BTreeSet<String>,
}

impl Run {
    fn of(past: Past) -> Self {
        let Settings {
            name,
            started_ns,
            file,
            params,
            size,
            resolution,
            symbols,
            ..
        } = past.settings;
        let weekly = TimeFrame::parse(&resolution) == Ok(TimeFrame::W1);
        let mut on: BTreeMap<InstrumentId, DaySet> = BTreeMap::new();
        for bar in past.bars.iter().filter(|bar| bar.traded) {
            if let Ok(share) = bar.symbol.parse() {
                let days = on.entry(share).or_default();
                days.insert(day_of(bar.open_ns));
                if weekly {
                    days.extend(days_between(bar.open_ns, bar.close_ns));
                }
            }
        }
        if weekly {
            // Of a week that came too late to trade on, nobody knows that it was on.
            let late = past.bars.iter().filter(|bar| !bar.traded);
            let late: BTreeSet<(InstrumentId, NaiveDate)> = late
                .filter_map(|bar| Some((bar.symbol.parse().ok()?, bar)))
                .flat_map(|(share, bar): (InstrumentId, _)| {
                    days_between(bar.open_ns, bar.close_ns).map(move |day| (share.clone(), day))
                })
                .collect();
            // The week that is not over yet, as long as it was on.
            for (share, days) in &mut on {
                let Some(last) = days.last().copied() else {
                    continue;
                };
                let week = last.iter_days().skip(1).take(7);
                let week = week.take_while(|day| *day <= day_of(past.last_ns));
                days.extend(week.filter(|day| !late.contains(&(share.clone(), *day))));
            }
        }
        Self {
            name: name.trim().to_string(),
            started: day_of(started_ns),
            settings: format!("{file:?} {params} {size:?} {resolution}"),
            shares: symbols.iter().filter_map(|s| s.parse().ok()).collect(),
            on,
            filled: past.filled,
        }
    }

    /// The last day it is known to have been on.
    fn last(&self) -> NaiveDate {
        let last = self.on.values().filter_map(|days| days.last()).max();
        last.copied().unwrap_or(self.started)
    }

    /// The first day of `share` that counts. A start in the evening is too late for its own day.
    fn first_of(&self, share: &InstrumentId) -> NaiveDate {
        let next = self.started.succ_opt().unwrap_or(self.started);
        let on = self.on.get(share).and_then(|days| days.first());
        on.map_or(next, |on| next.min(*on))
    }
}

/// Every start of `run`, and the days that `run --once` says it missed.
#[derive(Debug, Clone, Default)]
pub(super) struct Runs {
    pub(super) runs: Vec<Run>,
    pub(super) missed: BTreeMap<String, BTreeMap<InstrumentId, DaySet>>,
}

impl Runs {
    /// Read the files beside `account`.
    pub(super) fn read(account: &Path) -> Result<Self> {
        let runs = run_log::read_all(&run_log::dir_beside(account))?;
        let mut all = Self {
            runs: runs.into_iter().map(Run::of).collect(),
            missed: BTreeMap::new(),
        };
        let dir = run_days::dir_beside(account);
        for name in all.names() {
            // The lines of `run-history` say the same, so a damaged file here costs nothing.
            let Ok(saved) = run_days::look(&dir, &name) else {
                continue;
            };
            let mut missed = BTreeMap::new();
            for (share, kept) in saved.shares {
                let days: DaySet = kept.missed.iter().filter_map(|d| d.parse().ok()).collect();
                if let Ok(share) = share.parse()
                    && !days.is_empty()
                {
                    missed.insert(share, days);
                }
            }
            all.missed.insert(name, missed);
        }
        Ok(all)
    }

    pub(super) fn names(&self) -> BTreeSet<String> {
        self.runs.iter().map(|r| r.name.clone()).collect()
    }

    /// Forget the starts whose fills are not among `known`, and every older one: they belong to an account that was
    /// removed, which is how a user begins again.
    pub(super) fn forget_lost(&mut self, known: &BTreeSet<&str>) {
        let lost = |r: &&Run| r.filled.iter().any(|id| !known.contains(id.as_str()));
        let last_lost = self.runs.iter().filter(lost).map(|r| r.started).max();
        if let Some(last_lost) = last_lost {
            self.runs
                .retain(|r| r.started > last_lost || (r.started == last_lost && !lost(&r)));
        }
    }

    /// The starts of the strategy `name` with a share in `currency`.
    fn of(&self, name: &str, currency: Currency) -> Vec<(&Run, BTreeSet<&InstrumentId>)> {
        let here = |s: &&InstrumentId| s.infer_currency(Currency::USD) == currency;
        self.runs
            .iter()
            .filter(|r| r.name == name)
            .map(|r| (r, r.shares.iter().chain(r.on.keys()).filter(here).collect()))
            .filter(|(_, shares): &(_, BTreeSet<_>)| !shares.is_empty())
            .collect()
    }

    /// The first day that counts for the strategy.
    pub(super) fn first_day(&self, name: &str, currency: Currency) -> Option<NaiveDate> {
        let runs = self.of(name, currency);
        let firsts = runs
            .iter()
            .flat_map(|(run, shares)| shares.iter().map(|s| run.first_of(s)));
        firsts.min()
    }

    /// Whether the strategy ran with more than one set of settings.
    pub(super) fn changed(&self, name: &str, currency: Currency) -> bool {
        let runs = self.of(name, currency);
        let settings: BTreeSet<&str> = runs.iter().map(|(r, _)| r.settings.as_str()).collect();
        settings.len() > 1
    }

    /// The days in `calendar`, up to `as_of`, on which the strategy was on and off. A day is off when one of the
    /// shares it ran with then missed it, and `priced` says that the share traded. `traded` has the day of the
    /// first trade of each share. `None` when it is not known for the whole time.
    pub(super) fn days(
        &self,
        (name, currency): (&str, Currency),
        traded: &BTreeMap<InstrumentId, NaiveDate>,
        calendar: &DaySet,
        priced: impl Fn(&InstrumentId, NaiveDate) -> bool,
        as_of: NaiveDate,
    ) -> Option<Days> {
        let runs = self.of(name, currency);
        let missed = self.missed.get(name);
        let shares: BTreeSet<&InstrumentId> = runs.iter().flat_map(|r| r.1.clone()).collect();
        let mut due_days = DaySet::new();
        let mut off = DaySet::new();
        for share in &shares {
            let with: Vec<&Run> = runs
                .iter()
                .filter(|(_, shares)| shares.contains(share))
                .map(|(r, _)| *r)
                .collect();
            let first = with.iter().map(|r| r.first_of(share)).min()?;
            if traded.get(*share).is_some_and(|day| *day < first) {
                return None;
            }
            // Until a later start goes on without it.
            let last = with.iter().map(|r| r.last()).max()?;
            let without = runs.iter().filter(|(_, shares)| !shares.contains(share));
            let until = without.map(|(r, _)| r.started).filter(|d| *d > last).min();
            let late = missed.and_then(|m| m.get(*share));
            let is_late = |d: &NaiveDate| late.is_some_and(|days| days.contains(d));
            let on = |d: &NaiveDate| {
                let on = |r: &&Run| r.on.get(*share).is_some_and(|days| days.contains(d));
                with.iter().any(on) && !is_late(d)
            };
            let known_late = late.into_iter().flatten();
            for day in calendar.iter().chain(known_late) {
                let in_time = *day >= first && *day <= as_of && until.is_none_or(|end| *day < end);
                if in_time {
                    due_days.insert(*day);
                    if !on(day) && (priced(share, *day) || is_late(day)) {
                        off.insert(*day);
                    }
                }
            }
        }
        if shares.is_empty() || traded.keys().any(|share| !shares.contains(share)) {
            return None;
        }
        Some(Days { all: due_days, off })
    }
}

/// The market days since a strategy began.
pub(super) struct Days {
    pub(super) all: DaySet,
    pub(super) off: DaySet,
}
