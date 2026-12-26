//! On which days a paper strategy was on, from the files that `run` keeps beside the paper account. They are read
//! as plain JSON, line by line, so that one that is new or damaged costs only itself.

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use stockwise_types::{Currency, InstrumentId};

type DaySet = BTreeSet<NaiveDate>;

/// The UTC day of a time. The sessions in India and the United States each lie within one.
pub(super) fn day_of(ts_ns: i64) -> NaiveDate {
    DateTime::from_timestamp_nanos(ts_ns).date_naive()
}

/// One start of `run`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Run {
    pub(super) name: String,
    pub(super) started: NaiveDate,
    /// All that makes two starts the same strategy, besides the name and the shares.
    pub(super) settings: String,
    pub(super) shares: BTreeSet<InstrumentId>,
    /// Days on whose bars it could trade, for each share. One bar of a day is enough.
    pub(super) on: BTreeMap<InstrumentId, DaySet>,
    /// Ids of its orders that filled.
    pub(super) filled: BTreeSet<String>,
}

impl Run {
    /// `None` when `text` does not begin with a start.
    pub(super) fn parse(text: &str) -> Option<Self> {
        let mut lines = text
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok());
        let start = lines.next()?;
        let start = start.get("start")?;
        let shares = start["symbols"].as_array().into_iter().flatten();
        let settings = ["file", "params", "size", "resolution"].map(|key| start[key].to_string());
        let mut run = Self {
            name: start["name"].as_str()?.trim().to_string(),
            started: day_of(start["started_ns"].as_i64()?),
            settings: settings.join(" "),
            shares: shares.filter_map(|s| s.as_str()?.parse().ok()).collect(),
            on: BTreeMap::new(),
            filled: BTreeSet::new(),
        };
        for line in lines {
            if let Some(id) = line["filled"]["id"].as_str() {
                run.filled.insert(id.to_string());
            }
            let bar = &line["bar"];
            let share = bar["symbol"].as_str().and_then(|s| s.parse().ok());
            if let (Some(share), Some(open)) = (share, bar["open_ns"].as_i64())
                && bar["traded"] == true
            {
                run.on.entry(share).or_default().insert(day_of(open));
            }
        }
        Some(run)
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
        let files_of_run = files(&account.with_file_name("run-history"), "jsonl")?;
        let mut all = Self {
            runs: files_of_run
                .iter()
                .filter_map(|(_, text)| Run::parse(text))
                .collect(),
            missed: BTreeMap::new(),
        };
        for (name, text) in files(&account.with_file_name("run-days"), "json")? {
            let Ok(saved) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            for (share, kept) in saved["shares"].as_object().into_iter().flatten() {
                let days = kept["missed"].as_array().into_iter().flatten();
                let days: DaySet = days.filter_map(|d| d.as_str()?.parse().ok()).collect();
                if let Ok(share) = share.parse()
                    && !days.is_empty()
                {
                    let missed = all.missed.entry(plain_file_name(&name)).or_default();
                    missed.insert(share, days);
                }
            }
        }
        Ok(all)
    }

    pub(super) fn names(&self) -> BTreeSet<String> {
        let runs = self.runs.iter().map(|r| r.name.clone());
        runs.chain(self.missed.keys().cloned()).collect()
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

/// Name and text of each file in `folder` that ends in `ending`. No folder is no files.
fn files(folder: &Path, ending: &str) -> Result<Vec<(String, String)>> {
    let cannot = |path: &Path| format!("cannot read {}", path.display());
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| cannot(folder)),
    };
    let mut files = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == ending) {
            let text = std::fs::read(&path).with_context(|| cannot(&path))?;
            let name = path.file_stem().unwrap_or_default().to_string_lossy();
            let text = String::from_utf8_lossy(&text);
            files.push((name.into_owned(), text.into_owned()));
        }
    }
    files.sort();
    Ok(files)
}

/// `run --once` writes a character that a file name cannot have as `%20.`, its number in hexadecimal.
fn plain_file_name(name: &str) -> String {
    let mut out = String::new();
    let mut rest = name;
    while let Some((before, after)) = rest.split_once('%') {
        out.push_str(before);
        let coded = after.split_once('.').and_then(|(code, rest)| {
            let c = char::from_u32(u32::from_str_radix(code, 16).ok()?)?;
            Some((c, rest))
        });
        let (c, after) = coded.unwrap_or(('%', after));
        out.push(c);
        rest = after;
    }
    out + rest
}
