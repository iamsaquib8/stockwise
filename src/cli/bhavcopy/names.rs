//! What a share was called before. The daily files have the ISIN of every symbol, so a new symbol for
//! the same company shows, and so does an old symbol that another company has now.
//!
//! Bars stay stored under the symbol of their day. [`trace`] says which stretch of which symbol belongs
//! to the share that was asked for.

use super::{CLOSE_NS, KIND, Source, Store, Stored, Wanted, date_of, day_ns};
use anyhow::Result;
use chrono::{Datelike, NaiveDate};
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use stockwise_types::InstrumentId;
use stockwise_vault::Vault;
use stockwise_venues::feeds::bhavcopy::{DayFile, parse_day, same_company};

/// A new symbol follows the old one within this many sessions, also when the share was halted for it.
const LOOK: usize = 30;
/// More symbols than any share has had.
const MOST: usize = 10;

/// One row of a daily file, without its prices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Name {
    pub(super) symbol: String,
    pub(super) code: String,
    pub(super) isin: String,
}

impl Name {
    fn is(&self, key: &str) -> bool {
        self.symbol.eq_ignore_ascii_case(key) || (!self.code.is_empty() && self.code == key)
    }
}

/// The names of the saved file of `day`. `None` without one that can be read.
pub(super) fn on(store: &Store, file: DayFile, day: NaiveDate) -> Result<Option<Arc<Vec<Name>>>> {
    // The shares of a basket look at the same few days.
    type Read = HashMap<PathBuf, Arc<Vec<Name>>>;
    static READ: LazyLock<Mutex<Read>> = LazyLock::new(Mutex::default);
    let path = store.path(file, day);
    let read = || READ.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(names) = read().get(&path) {
        return Ok(Some(names.clone()));
    }
    let Stored::File(body) = store.read(file, day)? else {
        return Ok(None);
    };
    let Ok(parsed) = parse_day(file, day, &body) else {
        return Ok(None);
    };
    let names = parsed.rows.into_iter().map(|row| Name {
        symbol: row.symbol,
        code: row.code,
        isin: row.isin,
    });
    let names = Arc::new(names.collect::<Vec<_>>());
    read().insert(path, names.clone());
    Ok(Some(names))
}

/// The time in which a share had one symbol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Part {
    pub(super) symbol: String,
    /// Where its bars are stored.
    pub(super) raw: InstrumentId,
    /// First and last day that count.
    pub(super) first: NaiveDate,
    pub(super) last: NaiveDate,
}

impl Part {
    /// First and last nanosecond.
    pub(super) fn range(&self) -> (i64, i64) {
        (day_ns(self.first), day_ns(self.last) + CLOSE_NS)
    }
}

/// The symbols under which the share of `parts` can be listed on `session`: on the first day of a new
/// one, and while the share was halted for it, both.
pub(super) fn symbols_on(parts: &[Part], session: NaiveDate) -> Vec<&str> {
    let named = parts.iter().enumerate().filter(|(at, part)| {
        let since = at.checked_sub(1).map(|before| parts[before].last);
        let until = parts.get(at + 1).map_or(part.last, |next| next.first);
        since.is_none_or(|since| session > since) && session <= until
    });
    named.map(|(_, part)| part.symbol.as_str()).collect()
}

/// What [`trace`] found.
#[derive(Debug, Default)]
pub(super) struct Traced {
    /// Oldest first. The bars of the oldest may not be loaded yet.
    pub(super) parts: Vec<Part>,
    /// ISINs of the share, from one day of each month.
    pub(super) isins: BTreeSet<String>,
    /// Days on which the company got a new ISIN, as after a split.
    pub(super) new_isin: Vec<NaiveDate>,
    /// What the user has to know.
    pub(super) warnings: Vec<String>,
}

impl Traced {
    /// One sentence for each change of the symbol.
    pub(super) fn renamed(&self) -> Vec<String> {
        let changes = self.parts.windows(2);
        changes
            .map(|pair| {
                format!(
                    "{} was {} until {}; the prices from before are included",
                    pair[1].symbol, pair[0].symbol, pair[0].last
                )
            })
            .collect()
    }
}

/// First of `days`, which ascend, from which on `is_new` holds; `end` if it is none of them.
fn first_new(
    days: &[NaiveDate],
    end: NaiveDate,
    is_new: impl Fn(NaiveDate) -> Result<bool>,
) -> Result<NaiveDate> {
    let (mut low, mut high) = (0, days.len());
    while low < high {
        let middle = (low + high) / 2;
        if is_new(days[middle])? {
            high = middle;
        } else {
            low = middle + 1;
        }
    }
    Ok(days.get(low).copied().unwrap_or(end))
}

/// Follow the share `wanted` back through its saved bars of `[from, to]` and the daily files they are from.
/// The last of its bars says which company is meant.
///
/// One day of each month is looked at, and the days between two only when the company differs. Files
/// without ISINs, from before 2011 or so, show neither a new symbol nor another company.
pub(super) fn trace(
    vault: &Vault,
    source: Source,
    wanted: &Wanted,
    (from, to): (i64, i64),
) -> Result<Traced> {
    let mut traced = Traced::default();
    let mut part = Part {
        symbol: wanted.keys[0].clone(),
        raw: wanted.raw.clone(),
        first: DayFile::NseShares.first_day(),
        last: NaiveDate::from_ymd_opt(2200, 1, 1).unwrap_or_default(),
    };
    if wanted.file == DayFile::NseIndices {
        traced.parts.push(part);
        return Ok(traced);
    }
    let (store, file) = (Store::new(vault), wanted.file);
    let sessions = store.days(file)?;
    let isin_on = |symbol: &str, day: NaiveDate| -> Result<Option<String>> {
        let names = on(&store, file, day)?;
        let row = names.and_then(|names| names.iter().find(|n| n.is(symbol)).cloned());
        Ok(row.map(|n| n.isin).filter(|isin| !isin.is_empty()))
    };
    // The nearest later day with an ISIN of the share, and that ISIN.
    let mut known: Option<(NaiveDate, String)> = None;
    loop {
        let (first, last) = part.range();
        let bars = vault.read_bars(&part.raw, KIND, from.max(first), to.min(last))?;
        let days: Vec<NaiveDate> = bars.iter().map(|b| date_of(b.open_ts_ns)).collect();
        let (Some(&oldest), Some(&newest)) = (days.first(), days.last()) else {
            traced.parts.push(part);
            break;
        };
        let mut looks = vec![newest];
        let months = days.chunk_by(|a, b| (a.year(), a.month()) == (b.year(), b.month()));
        looks.extend(months.rev().map(|month| month[0]).filter(|d| *d != newest));
        let mut begins = None;
        for day in looks {
            let Some(isin) = isin_on(&part.symbol, day)? else {
                continue;
            };
            if let Some((later, ours)) = known.as_ref().filter(|(_, ours)| *ours != isin) {
                let from = days.partition_point(|d| *d <= day);
                let until = days.partition_point(|d| d <= later);
                let between = &days[from..until];
                match same_company(&isin, ours) {
                    Some(false) => {
                        begins = Some(first_new(between, *later, |d| {
                            let isin = isin_on(&part.symbol, d)?;
                            Ok(isin.is_some_and(|isin| same_company(&isin, ours) == Some(true)))
                        })?);
                        break;
                    }
                    Some(true) => traced.new_isin.push(first_new(between, *later, |d| {
                        Ok(isin_on(&part.symbol, d)?.as_ref() == Some(ours))
                    })?),
                    None => {}
                }
            }
            traced.isins.insert(isin.clone());
            known = Some((day, isin));
        }
        if let Some(day) = begins {
            traced.warnings.push(format!(
                "until {day} {} was the symbol of another company, whose prices are left out",
                part.symbol
            ));
        }
        if traced.parts.is_empty()
            && let Some((_, ours)) = &known
            && let Some((day, new)) = later_name(&store, file, &sessions, newest, to, ours)?
            && !new.is(&part.symbol)
        {
            traced.warnings.push(format!(
                "is called {} since {day}; ask for {}{} to get newer prices",
                new.symbol,
                new.symbol,
                source.shares().1
            ));
        }
        let first = begins.unwrap_or(oldest);
        let Some((_, ours)) = known.clone() else {
            traced.parts.push(part);
            break;
        };
        let before = sessions.partition_point(|d| *d < first);
        let recent = sessions[..before].iter().rev().take(LOOK);
        let mut former = None;
        for &session in recent.take_while(|d| day_ns(**d) + super::OPEN_NS >= from) {
            let names = on(&store, file, session)?.unwrap_or_default();
            let same = |n: &&Name| same_company(&n.isin, &ours) == Some(true);
            let found: Vec<Name> = names.iter().filter(same).cloned().collect();
            if !found.is_empty() {
                former = Some((session, found));
                break;
            }
        }
        let symbol = part.symbol.clone();
        part.first = if former.is_some() {
            first
        } else {
            begins.unwrap_or(part.first)
        };
        traced.parts.push(part);
        let Some((session, found)) = former else {
            break;
        };
        // Not in the saved bars, but not under another name either.
        if found.iter().any(|n| n.is(&symbol)) || traced.parts.len() >= MOST {
            break;
        }
        let [old] = found.as_slice() else {
            let all: Vec<&str> = found.iter().map(|n| n.symbol.as_str()).collect();
            traced.warnings.push(format!(
                "had more than one symbol on {session} ({}), so prices from before {first} are left out",
                all.join(", ")
            ));
            break;
        };
        part = Part {
            symbol: old.symbol.clone(),
            raw: InstrumentId::try_new(
                source.raw_venue(),
                &format!("{}{}", old.symbol, source.shares().1),
            )?,
            first: DayFile::NseShares.first_day(),
            last: session,
        };
        known = Some((first, ours));
    }
    traced.parts.reverse();
    traced.new_isin.reverse();
    Ok(traced)
}

/// The next row of the company `ours` after `newest`, the last day of its bars, and up to `to`.
fn later_name(
    store: &Store,
    file: DayFile,
    sessions: &[NaiveDate],
    newest: NaiveDate,
    to: i64,
    ours: &str,
) -> Result<Option<(NaiveDate, Name)>> {
    let next = sessions.partition_point(|d| *d <= newest);
    let later = sessions[next..].iter().take(LOOK);
    for &day in later.take_while(|d| day_ns(**d) <= to) {
        let names = on(store, file, day)?.unwrap_or_default();
        let found = names
            .iter()
            .find(|n| same_company(&n.isin, ours) == Some(true));
        if let Some(name) = found {
            return Ok(Some((day, name.clone())));
        }
    }
    Ok(None)
}

/// What the files of another exchange have for some ISINs.
#[derive(Debug, Default)]
pub(super) struct Found {
    pub(super) symbols: BTreeSet<String>,
    /// Whether there was any file to look at.
    pub(super) looked: bool,
    /// Of the days asked for, the first one looked at, and the first day with one of the symbols.
    pub(super) looked_from: Option<NaiveDate>,
    pub(super) since: Option<NaiveDate>,
}

/// The symbols that `file` has had for `isins` from `first` to `last`, by one saved day of each month.
pub(super) fn symbols_of(
    store: &Store,
    file: DayFile,
    isins: &BTreeSet<String>,
    (first, last): (NaiveDate, NaiveDate),
) -> Result<Found> {
    let mut found = Found::default();
    let mut days = store.days(file)?;
    // The file of the first month can be from before the first of these days.
    let from = first.with_day(1).unwrap_or(first);
    days.retain(|day| (from..=last).contains(day));
    let looks = days
        .chunk_by(|a, b| (a.year(), a.month()) == (b.year(), b.month()))
        .map(|month| month[0])
        .chain(days.last().copied());
    for day in looks {
        let Some(names) = on(store, file, day)? else {
            continue;
        };
        found.looked = true;
        if day >= first {
            found.looked_from.get_or_insert(day);
        }
        let ours = |n: &&Name| {
            let same = |isin: &String| same_company(isin, &n.isin) == Some(true);
            isins.iter().any(same)
        };
        for name in names.iter().filter(ours) {
            found.symbols.insert(name.symbol.clone());
            found.since.get_or_insert(day);
        }
    }
    Ok(found)
}
