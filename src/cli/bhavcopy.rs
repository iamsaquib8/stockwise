//! Prices from the exchanges' own daily files (`--source nse` / `--source bse`).
//!
//! Every downloaded file is kept under `bhavcopy/` in the vault, so no file is asked for
//! twice, whichever symbol needs it. Bars go into the vault exactly as traded, under a
//! separate `NSE-RAW:` or `BSE-RAW:` name, so they never mix with another venue's bars.
//! Splits and bonuses are applied when bars are read: a new split then changes no stored
//! price, the stored prices can be checked against the exchange's file, and ratios such as
//! 2:3 lose nothing to rounding. Dividends are not adjusted for.
//!
//! BSE prices use NSE's list of splits as well: both exchanges trade the same shares, which have one
//! ISIN, and a split takes effect on both on one day. Also by ISIN, [`names`] finds what a share was
//! called before and keeps two companies with one symbol apart.

mod names;

use self::names::{Part, Traced, trace};
use crate::cli::error::{CliError, bail_invalid};
use crate::cli::history::{DAY_NS, clear_progress, date_range, day_of, missing, now_ns};
use crate::cli::{OutputFormat, runtime, symbols};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Datelike, Days, NaiveDate, Weekday};
use clap::ValueEnum;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::IsTerminal;
use std::path::PathBuf;
use stockwise_types::{Bar, InstrumentId, Price, private_fs};
use stockwise_vault::{SegmentKind, SegmentMeta, Vault};
use stockwise_venues::VenueError;
use stockwise_venues::feeds::bhavcopy::{
    ActionEffect, BhavcopyClient, CorporateAction, DayFile, DayRow, ENABLED, ParsedDay, UNDATED,
    parse_actions, parse_day, same_company,
};
use stockwise_venues::history::{no_lead_text, set_aside_text, without_hole};

const KIND: SegmentKind = SegmentKind::Bars1d;
/// 09:15 and 15:30 in India, in UTC nanoseconds of the day: the stamps other venues use.
const OPEN_NS: i64 = (3 * 60 + 45) * 60 * 1_000_000_000;
const CLOSE_NS: i64 = 10 * 3_600 * 1_000_000_000;
const IST_NS: i64 = (5 * 60 + 30) * 60 * 1_000_000_000;
/// The exchanges are never closed for this many weekdays in a row, so by then the files
/// have moved or never existed.
const MAX_MISSING: usize = 8;
/// A backtest tops up this many days by itself; more is a job for `vault pull`.
const MAX_TOP_UP_DAYS: i64 = 45;

/// Yahoo-style index symbols and their names in NSE's index file, newest first.
const INDICES: &[(&str, &[&str])] = &[
    ("^NSEI", &["Nifty 50", "CNX Nifty"]),
    ("^NSEBANK", &["Nifty Bank", "CNX Bank"]),
    ("^CNXIT", &["Nifty IT", "CNX IT"]),
    ("^INDIAVIX", &["India VIX"]),
];

/// An exchange whose daily files can be used instead of the default feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Source {
    /// National Stock Exchange of India.
    Nse,
    /// BSE (Bombay Stock Exchange).
    Bse,
}

impl Source {
    /// The value typed on the command line.
    pub fn name(self) -> &'static str {
        match self {
            Self::Nse => "nse",
            Self::Bse => "bse",
        }
    }

    /// Where the prices are from, for a reader.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Nse => "NSE daily files",
            Self::Bse => "BSE daily files",
        }
    }

    /// Vault prefix of the bars, which are stored as traded.
    fn raw_venue(self) -> &'static str {
        match self {
            Self::Nse => "NSE-RAW",
            Self::Bse => "BSE-RAW",
        }
    }

    fn shares(self) -> (DayFile, &'static str) {
        match self {
            Self::Nse => (DayFile::NseShares, ".NS"),
            Self::Bse => (DayFile::BseShares, ".BO"),
        }
    }

    /// The refusal of a share that the files do not have.
    fn lacks(self, id: &InstrumentId, more: &str) -> anyhow::Error {
        CliError::NotInFiles {
            id: id.clone(),
            suffix: self.shares().1,
            message: format!(
                "`{id}` is not in the {} files{more}",
                self.name().to_uppercase()
            ),
        }
        .into()
    }

    /// Stands for every share when coverage is recorded.
    fn whole_market(self) -> Result<InstrumentId> {
        Ok(InstrumentId::try_new(self.raw_venue(), "*")?)
    }
}

/// Refuse the exchange files while they are switched off, before anything is loaded.
pub fn ensure_enabled() -> Result<()> {
    if !ENABLED {
        bail_invalid!(
            "prices from the exchanges' own files are off in this version while we check the terms of NSE and BSE; \
             Indian shares work with Yahoo's prices, for example `stockwise vault pull RELIANCE.NS`"
        );
    }
    Ok(())
}

/// Refuse stored exchange prices where the splits would not be applied.
pub fn refuse_raw(id: &InstrumentId) -> Result<()> {
    if id.venue().ends_with("-RAW") {
        ensure_enabled()?;
        bail_invalid!(
            "`{id}` holds prices as traded, without splits; use `{} --source {}`",
            id.symbol(),
            id.venue().trim_end_matches("-RAW").to_ascii_lowercase()
        );
    }
    Ok(())
}

/// One series to take out of the daily files.
#[derive(Debug, Clone)]
struct Wanted {
    file: DayFile,
    /// Names or numbers the file may use for it.
    keys: Vec<String>,
    /// Where its bars are stored.
    raw: InstrumentId,
}

impl Wanted {
    fn new(source: Source, id: &InstrumentId) -> Result<Self> {
        let raw = |symbol: &str| InstrumentId::try_new(source.raw_venue(), symbol);
        if source == Source::Nse
            && let Some((symbol, names)) = INDICES.iter().find(|(s, _)| *s == id.symbol())
        {
            return Ok(Self {
                file: DayFile::NseIndices,
                keys: names.iter().map(ToString::to_string).collect(),
                raw: raw(symbol)?,
            });
        }
        let (file, suffix) = source.shares();
        let ticker = match id.symbol().strip_suffix(suffix) {
            Some(ticker) if matches!(id.venue(), "AUTO" | "NSE" | "BSE" | "YAHOO") => ticker,
            None if id.venue().eq_ignore_ascii_case(source.name()) => id.symbol(),
            _ => {
                let more = if source == Source::Nse {
                    " or an index: ^NSEI, ^NSEBANK, ^CNXIT, ^INDIAVIX"
                } else {
                    " or 500325.BO"
                };
                let advice = format!("; type a share such as RELIANCE{suffix}{more}");
                return Err(source.lacks(id, &advice));
            }
        };
        if ticker.is_empty() || ticker.starts_with('^') {
            bail_invalid!(
                "`{id}` is not in the {} files",
                source.name().to_uppercase()
            );
        }
        Ok(Self {
            file,
            keys: vec![ticker.to_string()],
            raw: raw(&format!("{ticker}{suffix}"))?,
        })
    }

    fn matches(&self, row: &DayRow) -> bool {
        self.keys
            .iter()
            .any(|k| row.symbol.eq_ignore_ascii_case(k) || (!row.code.is_empty() && row.code == *k))
    }
}

/// The downloaded files, one per day and kind.
struct Store {
    root: PathBuf,
}

/// What is known about one day.
enum Stored {
    File(Vec<u8>),
    /// The exchange had no file, although it had a later one.
    Closed,
    Unknown,
}

impl Store {
    fn new(vault: &Vault) -> Self {
        Self {
            root: vault.root().join("bhavcopy"),
        }
    }

    fn dir(&self, file: DayFile) -> PathBuf {
        self.root.join(match file {
            DayFile::NseShares => "nse",
            DayFile::NseActions => "nse-actions",
            DayFile::NseIndices => "nse-indices",
            DayFile::BseShares => "bse",
        })
    }

    fn path(&self, file: DayFile, day: NaiveDate) -> PathBuf {
        let zip = file == DayFile::NseShares;
        self.dir(file)
            .join(format!("{day}.{}", if zip { "zip" } else { "csv" }))
    }

    fn read(&self, file: DayFile, day: NaiveDate) -> Result<Stored> {
        let path = self.path(file, day);
        match std::fs::read(&path) {
            Ok(body) => Ok(Stored::File(body)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Ok(if path.with_extension("none").exists() {
                    Stored::Closed
                } else {
                    Stored::Unknown
                })
            }
            Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
        }
    }

    fn write(&self, path: &std::path::Path, body: &[u8]) -> Result<()> {
        let dir = path.parent().unwrap_or(&self.root);
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        private_fs::create_dir_all(dir)
            .and_then(|()| private_fs::write(&tmp, body))
            .and_then(|()| std::fs::rename(&tmp, path))
            .with_context(|| format!("write {}", path.display()))
    }

    fn mark_closed(&self, file: DayFile, day: NaiveDate) -> Result<()> {
        self.write(&self.path(file, day).with_extension("none"), b"")
    }

    /// NSE's list of `day`; empty without one.
    fn actions(&self, day: NaiveDate) -> Result<Vec<CorporateAction>> {
        Ok(match self.read(DayFile::NseActions, day)? {
            Stored::File(body) => parse_actions(day, &body)?,
            _ => Vec::new(),
        })
    }

    /// Days with a stored file, ascending.
    fn days(&self, file: DayFile) -> Result<Vec<NaiveDate>> {
        let entries = match std::fs::read_dir(self.dir(file)) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).context("list downloaded daily files"),
        };
        let mut days: Vec<NaiveDate> = entries
            .filter_map(|entry| {
                let path = entry.ok()?.path();
                let kept = matches!(path.extension()?.to_str()?, "zip" | "csv");
                kept.then(|| path.file_stem()?.to_str()?.parse().ok())?
            })
            .collect();
        days.sort_unstable();
        Ok(days)
    }
}

fn day_ns(day: NaiveDate) -> i64 {
    day.signed_duration_since(NaiveDate::default()).num_days() * DAY_NS
}

fn date_of(ts_ns: i64) -> NaiveDate {
    DateTime::from_timestamp_nanos(ts_ns).date_naive()
}

fn today_in_india() -> NaiveDate {
    date_of(now_ns() + IST_NS)
}

fn is_weekend(day: NaiveDate) -> bool {
    matches!(day.weekday(), Weekday::Sat | Weekday::Sun)
}

fn bar_of(row: &DayRow, id: &InstrumentId, day: NaiveDate) -> Option<Bar> {
    let price = |p| Price::try_new(p).ok();
    let start = day_ns(day);
    Some(Bar {
        instrument: id.clone(),
        open_ts_ns: start + OPEN_NS,
        close_ts_ns: start + CLOSE_NS - 1,
        open: price(row.open)?,
        high: price(row.high)?,
        low: price(row.low)?,
        close: price(row.close)?,
        volume: row.volume,
    })
}

fn closes(parsed: ParsedDay) -> HashMap<String, Decimal> {
    let rows = parsed.rows.into_iter();
    rows.map(|r| (r.symbol, r.close)).collect()
}

/// What [`sync`] did.
#[derive(Debug, Default)]
struct Synced {
    sessions: usize,
    bars: usize,
    bad_rows: usize,
}

/// NSE's corporate actions for a session; `false` while they are not published yet.
async fn have_actions(client: &BhavcopyClient, store: &Store, day: NaiveDate) -> Result<bool> {
    let file = DayFile::NseActions;
    if !matches!(store.read(file, day)?, Stored::Unknown) {
        return Ok(true);
    }
    // NSE has published bundles with an empty list. Ask twice, in case the download was
    // damaged, then go on without; the lists before announce the day as well.
    let mut answer = client.fetch(file, day).await;
    if matches!(answer, Err(VenueError::Parse(_))) {
        answer = client.fetch(file, day).await;
    }
    let list = match answer {
        Err(VenueError::Parse(_)) => None,
        answer => answer?,
    };
    if let Some(body) = list {
        store.write(&store.path(file, day), &body)?;
    } else if day + Days::new(7) > today_in_india() {
        return Ok(false);
    } else {
        store.mark_closed(file, day)?;
    }
    Ok(true)
}

/// Load what the splits of BSE shares are read from, for the saved BSE sessions of `[from, to]`: NSE's list
/// of each day, and its prices, which have the ISIN of each symbol, for one day of each month and for
/// each day on which something takes effect.
async fn load_nse_lists(
    client: &BhavcopyClient,
    vault: &Vault,
    from: NaiveDate,
    to: NaiveDate,
) -> Result<()> {
    let store = Store::new(vault);
    let month = |day: NaiveDate| (day.year(), day.month());
    let mut months: BTreeSet<_> = store
        .days(DayFile::NseShares)?
        .into_iter()
        .map(month)
        .collect();
    let mut sessions = store.days(DayFile::BseShares)?;
    sessions.retain(|day| (from..=to).contains(day));
    let mut before: Option<(NaiveDate, Vec<CorporateAction>)> = None;
    for day in sessions {
        if std::io::stderr().is_terminal() {
            eprint!("\rNSE lists of splits: {day} ");
        }
        if !have_actions(client, &store, day).await? {
            break;
        }
        let list = store.actions(day)?;
        let last = before.as_ref().map(|(last, _)| *last);
        let mut listed = list.iter().chain(before.iter().flat_map(|(_, list)| list));
        let due = listed.any(|a| {
            a.kind == UNDATED || (a.ex_date <= day && last.is_none_or(|last| a.ex_date > last))
        });
        let file = DayFile::NseShares;
        if (due || !months.contains(&month(day)))
            && matches!(store.read(file, day)?, Stored::Unknown)
            && let Some(body) = client.fetch(file, day).await?
        {
            store.write(&store.path(file, day), &body)?;
            months.insert(month(day));
        }
        before = Some((day, list));
    }
    Ok(())
}

/// One pass over a stretch of days.
struct Pass<'a> {
    client: &'a BhavcopyClient,
    vault: &'a Vault,
    store: Store,
    file: DayFile,
    /// `None` for every share.
    wanted: Option<&'a Wanted>,
    source: Source,
    coverage_id: InstrumentId,
    /// Start of the stretch that `covered_to` ends.
    from: NaiveDate,
    /// Closes of the last session, to notice a session that was left out.
    prev: Option<HashMap<String, Decimal>>,
    last: Option<NaiveDate>,
    /// Weekend days that were not asked for.
    skipped: Vec<NaiveDate>,
    /// Days without a file, not yet known to be holidays.
    missing: Vec<NaiveDate>,
    month: BTreeMap<InstrumentId, Vec<Bar>>,
    report: Synced,
    /// Only find out whether every session has its file: nothing is stored in the vault, and a session
    /// without one is an error.
    rehearsal: bool,
}

impl<'a> Pass<'a> {
    fn new(
        client: &'a BhavcopyClient,
        vault: &'a Vault,
        source: Source,
        wanted: Option<&'a Wanted>,
        from: NaiveDate,
    ) -> Result<Self> {
        Ok(Self {
            client,
            vault,
            store: Store::new(vault),
            file: wanted.map_or(source.shares().0, |w| w.file),
            wanted,
            source,
            coverage_id: match wanted {
                Some(wanted) => wanted.raw.clone(),
                None => source.whole_market()?,
            },
            from,
            prev: None,
            last: None,
            skipped: Vec::new(),
            missing: Vec::new(),
            month: BTreeMap::new(),
            report: Synced::default(),
            rehearsal: false,
        })
    }

    async fn rows(&self, day: NaiveDate) -> Result<Option<ParsedDay>> {
        match self.store.read(self.file, day)? {
            Stored::Closed => return Ok(None),
            Stored::File(body) => {
                if let Ok(parsed) = parse_day(self.file, day, &body) {
                    return Ok(Some(parsed));
                }
                // Damaged on disk: download it again.
            }
            Stored::Unknown => {}
        }
        if std::io::stderr().is_terminal() {
            eprint!(
                "\r{} daily files: {day} ",
                self.source.name().to_uppercase()
            );
        }
        let Some(body) = self.client.fetch(self.file, day).await? else {
            return Ok(None);
        };
        self.store.write(&self.store.path(self.file, day), &body)?;
        Ok(Some(parse_day(self.file, day, &body)?))
    }

    /// Whether `next` continues from the last session: its "previous close" column then
    /// repeats that session's closes, and otherwise almost none of them.
    fn follows(&self, next: &ParsedDay) -> bool {
        let Some(prev) = &self.prev else { return false };
        let (mut same, mut compared) = (0, 0);
        for row in &next.rows {
            if let Some(close) = prev.get(&row.symbol) {
                compared += 1;
                if (row.prev_close - close).abs() <= close.abs() * dec!(0.0005) {
                    same += 1;
                }
            }
        }
        same * 2 > compared
    }

    /// Closes of the session before this stretch, downloaded when its file is not saved.
    async fn closes_before(&self) -> Result<Option<HashMap<String, Decimal>>> {
        for back in 1..=10 {
            let day = self.from - Days::new(back);
            if day < self.file.first_day() {
                break;
            }
            if let Some(parsed) = self.rows(day).await? {
                return Ok(Some(closes(parsed)));
            }
        }
        Ok(None)
    }

    /// Decide about the days without a file before the session of `day`. They were holidays
    /// if it continues from the session before them. If not, they stay uncovered, so that
    /// the next run asks for them again.
    fn settle(&mut self, day: NaiveDate, parsed: &ParsedDay) -> Result<()> {
        let (gone, later): (Vec<_>, Vec<_>) = self.missing.iter().partition(|d| **d < day);
        self.missing = later;
        if gone.is_empty() {
            return Ok(());
        }
        if self.follows(parsed) {
            for closed in gone {
                self.store.mark_closed(self.file, closed)?;
            }
            return Ok(());
        }
        let days: Vec<String> = gone.iter().map(ToString::to_string).collect();
        if self.rehearsal {
            bail!(
                "{} has no file for {}, and that is not known to be a holiday",
                self.source.name().to_uppercase(),
                days.join(", ")
            );
        }
        eprintln!(
            "warning: {} has no file for {}, and {}",
            self.source.name().to_uppercase(),
            days.join(", "),
            if self.prev.is_some() {
                "the next one shows that shares traded in between; run the command again later"
            } else {
                "there is no earlier one to tell whether it was a holiday"
            }
        );
        self.flush()?;
        (self.from, self.last) = (day, None);
        Ok(())
    }

    /// Take in one session. `false` when it is not complete yet.
    async fn session(&mut self, day: NaiveDate, parsed: ParsedDay) -> Result<bool> {
        if self.file == DayFile::NseShares && !have_actions(self.client, &self.store, day).await? {
            return Ok(false);
        }
        if self
            .last
            .is_some_and(|last| (last.year(), last.month()) != (day.year(), day.month()))
        {
            self.flush()?;
        }
        let suffix = self.source.shares().1;
        for row in &parsed.rows {
            let id = match self.wanted {
                Some(wanted) if wanted.matches(row) => wanted.raw.clone(),
                Some(_) => continue,
                None => InstrumentId::try_new(
                    self.source.raw_venue(),
                    &format!("{}{suffix}", row.symbol),
                )?,
            };
            if let Some(bar) = bar_of(row, &id, day) {
                self.month.entry(id).or_default().push(bar);
                self.report.bars += 1;
            }
        }
        self.report.sessions += 1;
        self.report.bad_rows += parsed
            .bad_rows
            .iter()
            .filter(|name| {
                self.wanted
                    .is_none_or(|w| w.keys.iter().any(|k| k.eq_ignore_ascii_case(name)))
            })
            .count();
        self.prev = Some(closes(parsed));
        self.last = Some(day);
        Ok(true)
    }

    /// Save the collected month and remember how far the download got.
    fn flush(&mut self) -> Result<()> {
        let month = std::mem::take(&mut self.month);
        if self.rehearsal {
            return Ok(());
        }
        self.vault.write_bars_batch(KIND, &month)?;
        if let Some(last) = self.last {
            self.vault.add_coverage(
                &self.coverage_id,
                KIND,
                day_ns(self.from),
                day_ns(last) + DAY_NS - 1,
            )?;
        }
        Ok(())
    }

    async fn run(&mut self, to: NaiveDate) -> Result<()> {
        for day in self.from.iter_days().take_while(|d| *d <= to) {
            if is_weekend(day) && matches!(self.store.read(self.file, day)?, Stored::Unknown) {
                self.skipped.push(day);
                continue;
            }
            let Some(parsed) = self.rows(day).await? else {
                self.missing.push(day);
                let open = self.missing.iter().filter(|d| !is_weekend(**d)).count();
                if open >= MAX_MISSING {
                    bail!(
                        "{} has no daily files from {} to {day}; they may have moved, or not go back that far",
                        self.source.name().to_uppercase(),
                        self.missing[0]
                    );
                }
                continue;
            };
            let unsure = !(self.missing.is_empty() && self.skipped.is_empty());
            if unsure && self.prev.is_none() {
                self.prev = self.closes_before().await?;
            }
            // Exchanges sometimes trade on a weekend. The next file shows it.
            if !self.follows(&parsed) {
                for weekend in std::mem::take(&mut self.skipped) {
                    match self.rows(weekend).await? {
                        Some(extra) => {
                            self.settle(weekend, &extra)?;
                            if !self.session(weekend, extra).await? {
                                return Ok(());
                            }
                        }
                        None => self.missing.push(weekend),
                    }
                }
            }
            self.settle(day, &parsed)?;
            if !self.session(day, parsed).await? {
                self.missing.push(day);
                break;
            }
            self.skipped.clear();
        }
        Ok(())
    }
}

/// Stretches of `[from, to]` that neither this series nor a whole-market load covers.
fn gaps(
    vault: &Vault,
    source: Source,
    wanted: Option<&Wanted>,
    from: NaiveDate,
    to: NaiveDate,
) -> Result<Vec<(NaiveDate, NaiveDate)>> {
    let mut covered = Vec::new();
    if wanted.is_none_or(|w| in_market_load(source, &w.raw)) {
        covered.extend(vault.coverage(&source.whole_market()?, KIND)?);
    }
    if let Some(wanted) = wanted {
        covered.extend(vault.coverage(&wanted.raw, KIND)?);
    }
    covered.sort_unstable();
    Ok(missing(&covered, day_ns(from), day_ns(to) + DAY_NS - 1)
        .into_iter()
        .map(|(a, b)| (date_of(a), date_of(b)))
        .collect())
}

/// Weekdays of `[from, to]` without prices that are not known to be holidays.
fn missing_days(
    vault: &Vault,
    source: Source,
    wanted: Option<&Wanted>,
    from: NaiveDate,
    to: NaiveDate,
) -> Result<Vec<NaiveDate>> {
    let store = Store::new(vault);
    let file = wanted.map_or(source.shares().0, |w| w.file);
    let mut days = Vec::new();
    for (first, last) in gaps(vault, source, wanted, from, to)? {
        for day in first.iter_days().take_while(|d| *d <= last) {
            if !is_weekend(day) && !matches!(store.read(file, day)?, Stored::Closed) {
                days.push(day);
            }
        }
    }
    Ok(days)
}

/// Days for which a backtest has no prices of one symbol.
#[derive(Debug, Clone, Serialize)]
pub struct MissingDays {
    /// Symbol as asked for.
    pub symbol: String,
    /// Weekdays not known to be holidays, `YYYY-MM-DD`.
    pub days: Vec<String>,
}

impl MissingDays {
    /// What is missing and why, for a reader.
    pub fn text(&self) -> String {
        const SHOWN: usize = 5;
        let mut days = self.days[..self.days.len().min(SHOWN)].join(", ");
        if self.days.len() > SHOWN {
            days.push_str(&format!(" and {} more", self.days.len() - SHOWN));
        }
        format!(
            "no {} prices for {days}: a holiday, or the exchange has not published all files of the day yet (they come in the evening)",
            self.symbol
        )
    }
}

fn dates(days: &[NaiveDate]) -> Vec<String> {
    days.iter().map(ToString::to_string).collect()
}

/// First and last day of a backtest; no first day when nothing is asked for or saved.
fn test_range(
    vault: &Vault,
    wanted: &Wanted,
    from: Option<i64>,
    to: Option<i64>,
) -> Result<(Option<NaiveDate>, NaiveDate)> {
    let today = today_in_india();
    // From the catalog, which still knows of a damaged first month.
    let saved = vault.list_segments(Some(&wanted.raw))?;
    let first = saved.iter().map(|s| s.min_ts_ns).min();
    let start = from.or(first).map(date_of);
    Ok((start, to.map_or(today, date_of).min(today)))
}

/// Which days [`load_bars`] had to leave out.
pub fn missing_for(
    source: Source,
    vault: &Vault,
    id: &InstrumentId,
    from: Option<i64>,
    to: Option<i64>,
) -> Result<Option<MissingDays>> {
    let wanted = Wanted::new(source, id)?;
    let (Some(start), end) = test_range(vault, &wanted, from, to)? else {
        return Ok(None);
    };
    let days = missing_days(vault, source, Some(&wanted), start, end)?;
    Ok((!days.is_empty()).then(|| MissingDays {
        symbol: id.symbol().to_string(),
        days: dates(&days),
    }))
}

/// Whether a load of the whole market has the series saved as `raw`: it reads no indices, and it
/// files BSE shares by ticker, so it says nothing about a number.
fn in_market_load(source: Source, raw: &InstrumentId) -> bool {
    let suffix = source.shares().1;
    let name = raw.symbol().strip_suffix(suffix).unwrap_or(raw.symbol());
    !name.starts_with('^') && !name.bytes().all(|b| b.is_ascii_digit())
}

/// Go through the days `first` to `last` as [`sync`] will, but store only the daily files. An error when
/// one cannot be had: then the prices of those days cannot be built again without a hole. There are
/// known to have been prices on the day `traded`.
async fn rehearse(
    client: &BhavcopyClient,
    vault: &Vault,
    source: Source,
    wanted: Option<&Wanted>,
    (first, last): (NaiveDate, NaiveDate),
    traded: Option<NaiveDate>,
) -> Result<()> {
    let mut pass = Pass {
        rehearsal: true,
        ..Pass::new(client, vault, source, wanted, first)?
    };
    if let Some(weekend) = traded.filter(|day| is_weekend(*day)) {
        // No later day of the month shows this session, so it would not be asked for.
        pass.rows(weekend).await?;
    }
    let ran = pass.run(last).await;
    clear_progress();
    ran?;
    if let Some(traded) = traded.filter(|day| pass.last.is_none_or(|last| last < *day)) {
        bail!(
            "{} does not have all files for {}",
            source.name().to_uppercase(),
            pass.missing.first().unwrap_or(&traded)
        );
    }
    Ok(())
}

/// What [`repair`] did.
struct Repaired {
    /// First and last day of each damaged month.
    months: Vec<(NaiveDate, NaiveDate)>,
    /// The series and the months whose files were moved.
    moved: Vec<(InstrumentId, (i64, i64))>,
}

/// Move damaged files of the stored bars in `[from, to]` out of the way and count their months as not
/// loaded, so that [`sync`] builds them again. Without `wanted`, those of every share. The daily files
/// they are built from come first: without every one of them nothing is moved.
async fn repair(
    client: &BhavcopyClient,
    vault: &Vault,
    source: Source,
    wanted: Option<&Wanted>,
    from: NaiveDate,
    to: NaiveDate,
) -> Result<Repaired> {
    let ids: BTreeSet<InstrumentId> = match wanted {
        Some(wanted) => [wanted.raw.clone()].into(),
        None => {
            let ids = vault.list_segments(None)?.into_iter().map(|s| s.instrument);
            ids.filter(|id| id.venue() == source.raw_venue() && in_market_load(source, id))
                .collect()
        }
    };
    let asked = (day_ns(from), day_ns(to) + DAY_NS - 1);
    let mut found = Vec::new();
    for id in &ids {
        for damaged in vault.damaged(id, KIND)? {
            if damaged.touches(asked) {
                found.push((id, damaged));
            }
        }
    }
    // One share can have been listed later than another, or dropped earlier.
    let mut months: BTreeMap<&str, (NaiveDate, NaiveDate)> = BTreeMap::new();
    let mut traded: BTreeMap<&str, NaiveDate> = BTreeMap::new();
    for (_, damaged) in &found {
        let first = date_of(damaged.span.0);
        let last = date_of(damaged.span.1).min(today_in_india());
        let days = months.entry(&damaged.period).or_insert((first, last));
        *days = (days.0.min(first), days.1.max(last));
        // Without its row in the catalog the days are those of the calendar.
        if damaged.records > 0 {
            let day = traded.entry(&damaged.period).or_insert(last);
            *day = last.max(*day);
        }
    }
    for (month, &days) in &months {
        rehearse(client, vault, source, wanted, days, traded.get(month).copied())
            .await
            .with_context(|| {
                format!(
                    "a saved file with prices of {month} is damaged or gone, and could not be built again from the daily files; it was left as it is"
                )
            })?;
    }
    let mut moved = Vec::new();
    for (id, damaged) in &found {
        // First, so that an interrupted repair does not leave a month that only seems to be loaded.
        if in_market_load(source, id) {
            let (first, last) = damaged.range;
            vault.cut_coverage(&source.whole_market()?, KIND, first, last)?;
        }
        for aside in vault.set_aside_damaged(id, KIND, damaged.range)? {
            eprintln!("warning: {}", set_aside_text(id, KIND, &aside));
        }
        moved.push(((*id).clone(), damaged.range));
    }
    Ok(Repaired {
        months: months.into_values().collect(),
        moved,
    })
}

/// Download and store what is missing of `[from, to]`. What was finished before an error
/// stays saved, and the next run carries on from there.
async fn sync(
    client: &BhavcopyClient,
    vault: &Vault,
    source: Source,
    wanted: Option<&Wanted>,
    from: NaiveDate,
    to: NaiveDate,
) -> Result<Synced> {
    let file = wanted.map_or(source.shares().0, |w| w.file);
    if from < file.first_day() {
        bail_invalid!(
            "{} files can be read from {}; use a later `--from`",
            source.name().to_uppercase(),
            file.first_day()
        );
    }
    let mut report = Synced::default();
    for (gap_from, gap_to) in gaps(vault, source, wanted, from, to)? {
        let mut pass = Pass {
            report,
            ..Pass::new(client, vault, source, wanted, gap_from)?
        };
        let ran = pass.run(gap_to).await;
        let saved = pass.flush();
        clear_progress();
        ran?;
        saved?;
        report = pass.report;
    }
    Ok(report)
}

/// Whether an open is about where a close and a ratio put it.
fn is_near(ratio: Decimal) -> bool {
    (dec!(0.75)..=dec!(1.3)).contains(&ratio)
}

/// The ratios of `actions` together.
fn combined<'a>(actions: impl IntoIterator<Item = &'a CorporateAction>) -> Decimal {
    actions
        .into_iter()
        .fold(Decimal::ONE, |all, action| match action.effect {
            ActionEffect::Factor { num, den } => all * num / den,
            ActionEffect::Unknown(_) => all,
        })
}

/// What NSE's lists say about one share.
#[derive(Debug, Default)]
struct Listed {
    /// Actions that went ex.
    actions: Vec<CorporateAction>,
    /// Days on which one could have been missed for want of a list.
    unlisted: Vec<NaiveDate>,
    /// What the user has to check.
    doubts: Vec<String>,
}

/// Under which NSE symbols the actions of a share are listed.
enum ListedAs<'a> {
    /// Those of an NSE share.
    Parts(&'a [Part]),
    /// A BSE share with these ISINs, and all symbols that NSE has had for them.
    Isins(&'a BTreeSet<String>, BTreeSet<String>),
}

impl ListedAs<'_> {
    fn on(&self, session: NaiveDate) -> Vec<&str> {
        match self {
            Self::Parts(parts) => names::symbols_on(parts, session),
            Self::Isins(_, symbols) => symbols.iter().map(String::as_str).collect(),
        }
    }
}

/// NSE's corporate actions for the share `listed_as` that go ex after the first of `bars`, which are as
/// traded, and up to the last. `file` is that of the bars.
fn stored_actions(
    store: &Store,
    file: DayFile,
    listed_as: &ListedAs<'_>,
    bars: &[Bar],
) -> Result<Listed> {
    let mut listed = Listed::default();
    let (Some(first), Some(last)) = (bars.first(), bars.last()) else {
        return Ok(listed);
    };
    let (first, last) = (date_of(first.open_ts_ns), date_of(last.open_ts_ns));
    let lists: BTreeSet<NaiveDate> = store.days(DayFile::NseActions)?.into_iter().collect();
    let sessions = store.days(file)?;
    let start = sessions.partition_point(|d| *d <= first);
    let mut before = first;
    let mut undated = BTreeSet::new();
    for &day in &sessions[start..] {
        if day > last {
            break;
        }
        // For long stretches the list of the ex-date itself has left out that day's actions,
        // while the one before announced them, so both count.
        let earlier = lists
            .range(..day)
            .next_back()
            .filter(|d| **d + Days::new(7) >= day);
        let own = lists.get(&day);
        if own.is_none() && earlier.is_none() {
            listed.unlisted.push(day);
        }
        let symbols = listed_as.on(day);
        let needles: Vec<String> = symbols.iter().map(|s| format!(",{s},")).collect();
        let read = |list: Option<&NaiveDate>| -> Result<Vec<CorporateAction>> {
            let Some(list) = list else {
                return Ok(Vec::new());
            };
            let Stored::File(body) = store.read(DayFile::NseActions, *list)? else {
                return Ok(Vec::new());
            };
            let text = String::from_utf8_lossy(&body);
            if !needles.iter().any(|needle| text.contains(needle)) {
                return Ok(Vec::new());
            }
            let mut found = parse_actions(*list, &body)?;
            found.retain(|a| symbols.contains(&a.symbol.as_str()));
            Ok(found)
        };
        let (mut own, mut earlier) = (read(own)?, read(earlier)?);
        let due = |a: &CorporateAction| a.ex_date > before && a.ex_date <= day;
        if let ListedAs::Isins(isins, _) = listed_as
            && own
                .iter()
                .chain(&earlier)
                .any(|a| due(a) || a.kind == UNDATED)
        {
            match names::on(store, DayFile::NseShares, day)? {
                Some(rows) => {
                    // NSE may have given the symbol to another company by then.
                    let other = |a: &CorporateAction| {
                        let row = rows.iter().find(|row| row.symbol == a.symbol);
                        row.is_some_and(|row| {
                            let same = |isin: &String| same_company(isin, &row.isin);
                            !isins.iter().any(|isin| same(isin) != Some(false))
                        })
                    };
                    own.retain(|a| !other(a));
                    earlier.retain(|a| !other(a));
                }
                // NSE was closed, so its next session has what was due.
                None if matches!(store.read(DayFile::NseShares, day)?, Stored::Closed) => continue,
                None => listed.unlisted.push(day),
            }
        }
        // On the day of a new symbol one list can have both. It is one action all the same.
        for list in [&mut own, &mut earlier] {
            let mut once: Vec<CorporateAction> = Vec::new();
            for mut action in std::mem::take(list) {
                action.symbol.clear();
                if !once.contains(&action) {
                    once.push(action);
                }
            }
            *list = once;
        }
        for list in [&mut earlier, &mut own] {
            for action in list.extract_if(.., |a| a.kind == UNDATED) {
                let ActionEffect::Unknown(text) = &action.effect else {
                    continue;
                };
                if undated.insert(text.clone()) {
                    listed.doubts.push(format!(
                        "NSE's list of {} has `{}` without its date, so its effect is unknown; it is adjusted for only if another list gives the date",
                        action.ex_date,
                        text.trim()
                    ));
                }
            }
        }
        let same =
            |a: &CorporateAction, b: &CorporateAction| (a.kind, &a.effect) == (b.kind, &b.effect);
        // An ex-date on which the market turned out to be closed goes to the next session.
        let mut today: Vec<CorporateAction> = own.iter().filter(|a| due(a)).cloned().collect();
        let mut dropped = earlier;
        // Listed again, for the same day or because it was postponed.
        dropped.retain(|action| {
            let again = |a: &CorporateAction| same(a, action) && a.ex_date >= action.ex_date;
            due(action) && !own.iter().any(again)
        });
        // An action that its own day no longer lists may also have been called off, so the
        // price has to allow it.
        let ratio = combined(&dropped);
        let mut happened = true;
        if ratio != Decimal::ONE {
            let at = bars.partition_point(|b| date_of(b.open_ts_ns) < day);
            let (close, open) = (bars[at - 1].close.as_decimal(), bars[at].open.as_decimal());
            let moved = open / close / combined(&today);
            happened = is_near(moved / ratio);
            // A small ratio can look like an ordinary day. Lists leave out more actions than
            // companies call off, so it counts, but the user hears of it.
            if !happened || is_near(moved) {
                listed.doubts.push(format!(
                    "NSE announced a split or bonus for {day} but left it out of that day's list; the price ({close} to {open}) {}",
                    if happened {
                        "allows it, so it is adjusted for, but does not prove it"
                    } else {
                        "does not fit it, so it is not adjusted for"
                    }
                ));
            }
        }
        if !happened {
            dropped.retain(|a| matches!(a.effect, ActionEffect::Unknown(_)));
        }
        today.append(&mut dropped);
        listed.actions.append(&mut today);
        before = day;
    }
    Ok(listed)
}

/// Restate bars before each ex-date in today's shares: prices by the ratio, volume by its
/// inverse.
fn adjust(bars: &mut [Bar], actions: &[CorporateAction]) -> Result<()> {
    for bar in bars {
        let day = date_of(bar.open_ts_ns);
        let (mut num, mut den) = (Decimal::ONE, Decimal::ONE);
        for action in actions.iter().filter(|a| a.ex_date > day) {
            if let ActionEffect::Factor { num: n, den: d } = action.effect {
                num *= n;
                den *= d;
            }
        }
        if num == den {
            continue;
        }
        for price in [&mut bar.open, &mut bar.high, &mut bar.low, &mut bar.close] {
            *price = Price::try_new((price.as_decimal() * num / den).round_dp(6))?;
        }
        bar.volume = (bar.volume * den / num).round();
    }
    Ok(())
}

/// How far a ratio is from no change, the same for a rise and a fall.
fn distance(ratio: Decimal) -> Decimal {
    ratio.max(Decimal::ONE / ratio)
}

/// Sessions of adjusted `bars` whose open does not fit the close before: more than 40% away,
/// or, where a ratio was applied, more than about 30% away or closer to the price without
/// the ratio. No ratio is taken from them; they only tell the user where to look.
fn jumps(bars: &[Bar], applied: &[CorporateAction]) -> Vec<String> {
    bars.windows(2)
        .filter_map(|pair| {
            let (before, after) = (pair[0].close.as_decimal(), pair[1].open.as_decimal());
            let ratio = after / before;
            let day = date_of(pair[1].open_ts_ns);
            let last = date_of(pair[0].open_ts_ns);
            let due = applied
                .iter()
                .filter(|a| a.ex_date > last && a.ex_date <= day);
            let factor = combined(due);
            let fine = if factor != Decimal::ONE {
                is_near(ratio) && distance(ratio) <= distance(ratio * factor)
            } else {
                (dec!(0.6)..=dec!(1.67)).contains(&ratio)
            };
            (!fine).then(|| format!("{day} ({before} to {after})"))
        })
        .collect()
}

/// Bars of one series as they are used.
struct Adjusted {
    bars: Vec<Bar>,
    /// The actions applied, and those of unknown effect.
    actions: Vec<CorporateAction>,
    /// What the user has to know about the prices.
    warnings: Vec<String>,
    /// Which bars are from the time of an earlier symbol.
    renamed: Vec<String>,
}

/// What NSE lists for a BSE share, found by its ISINs.
fn actions_of_bse(store: &Store, traced: &Traced, bars: &[Bar]) -> Result<Listed> {
    let days = (
        date_of(bars[0].open_ts_ns),
        date_of(bars[bars.len() - 1].open_ts_ns),
    );
    let on_nse = names::symbols_of(store, DayFile::NseShares, &traced.isins, days)?;
    let doubt = if on_nse.symbols.is_empty() {
        if on_nse.looked {
            "splits and bonuses are read from NSE's lists, and the NSE files do not have this share, so its \
             prices are as traded"
                .to_string()
        } else {
            "NSE's lists of splits and bonuses are not loaded for these days, so its prices are as traded; \
             `stockwise vault pull` with `--source bse` loads them"
                .to_string()
        }
    } else if let (Some(looked), Some(since)) = (on_nse.looked_from, on_nse.since)
        && looked < since
    {
        format!(
            "splits and bonuses are read from NSE's lists, and NSE did not have this share before {since}; \
             an earlier one would not be applied"
        )
    } else {
        String::new()
    };
    let mut listed = if on_nse.symbols.is_empty() {
        Listed::default()
    } else {
        let listed_as = ListedAs::Isins(&traced.isins, on_nse.symbols);
        stored_actions(store, DayFile::BseShares, &listed_as, bars)?
    };
    if !doubt.is_empty() {
        listed.doubts.push(doubt);
    }
    Ok(listed)
}

/// Days of a new ISIN, as after a split, for which `actions` has nothing.
fn unexplained(changed: &[NaiveDate], actions: &[CorporateAction]) -> Vec<String> {
    let near = |day: NaiveDate| {
        let days = |a: &CorporateAction| (a.ex_date - day).num_days().abs();
        actions.iter().any(|a| days(a) <= 7)
    };
    let left = changed.iter().filter(|day| !near(**day));
    left.map(ToString::to_string).collect()
}

/// Stored bars of one series, adjusted for splits and bonuses up to the last of them.
fn read_adjusted(
    vault: &Vault,
    source: Source,
    wanted: &Wanted,
    id: &InstrumentId,
    from: i64,
    to: i64,
) -> Result<Adjusted> {
    let traced = trace(vault, source, wanted, (from, to))?;
    let mut bars = Vec::new();
    for part in &traced.parts {
        let (first, last) = part.range();
        bars.extend(vault.read_bars(&part.raw, KIND, from.max(first), to.min(last))?);
    }
    let (mut actions, mut warnings) = (Vec::new(), Vec::new());
    if !bars.is_empty() && wanted.file != DayFile::NseIndices {
        warnings.extend(traced.warnings.iter().map(|text| format!("{id}: {text}")));
        let store = Store::new(vault);
        let listed = if wanted.file == DayFile::NseShares {
            let listed_as = ListedAs::Parts(&traced.parts);
            stored_actions(&store, wanted.file, &listed_as, &bars)?
        } else {
            actions_of_bse(&store, &traced, &bars)?
        };
        if let Some(day) = listed.unlisted.first() {
            // For a BSE share it can also be NSE's prices of the day that are missing.
            let what = if source == Source::Nse {
                "no corporate-action list"
            } else {
                "no corporate-action list, or no prices to check it with,"
            };
            warnings.push(format!(
                "NSE has {what} for {} days, the first {day}; a split of {id} on one of them may be missed",
                listed.unlisted.len()
            ));
        }
        actions = listed.actions;
        for action in &actions {
            if let ActionEffect::Unknown(text) = &action.effect {
                warnings.push(format!(
                    "{id}: `{}` on {} is not adjusted for; prices before it are not comparable",
                    text.trim(),
                    action.ex_date
                ));
            }
        }
        warnings.extend(listed.doubts.iter().map(|doubt| format!("{id}: {doubt}")));
        let new_isin = unexplained(&traced.new_isin, &actions);
        if !new_isin.is_empty() {
            warnings.push(format!(
                "{id}: got a new ISIN on {}, as after a split, and no split is listed for that; prices before it may not be comparable",
                new_isin.join(", ")
            ));
        }
        adjust(&mut bars, &actions)?;
        let found = jumps(&bars, &actions);
        if !found.is_empty() {
            warnings.push(format!(
                "{id}: the open does not fit the close before, also after adjusting; a split may be missing, or applied with a wrong ratio or date: {}",
                found[..found.len().min(5)].join(", ")
            ));
        }
    }
    for bar in &mut bars {
        bar.instrument = id.clone();
    }
    Ok(Adjusted {
        bars,
        actions,
        warnings,
        renamed: traced.renamed(),
    })
}

/// Load the bars from before a new symbol, which are saved under the old one. The daily files are those
/// that the new symbol was read from, so nothing is downloaded that is not missing there too. Without
/// `asked`, only damaged ones.
async fn load_former(
    client: &BhavcopyClient,
    vault: &Vault,
    source: Source,
    wanted: &Wanted,
    (from, to): (NaiveDate, NaiveDate),
    asked: bool,
) -> Result<()> {
    let mut done = BTreeSet::from([wanted.raw.clone()]);
    loop {
        // Its oldest part is new each time, until there is no earlier symbol.
        let traced = trace(
            vault,
            source,
            wanted,
            (day_ns(from), day_ns(to) + DAY_NS - 1),
        )?;
        let Some(part) = traced.parts.first() else {
            return Ok(());
        };
        if !done.insert(part.raw.clone()) {
            return Ok(());
        }
        let former = Wanted {
            file: wanted.file,
            keys: vec![part.symbol.clone()],
            raw: part.raw.clone(),
        };
        let days = (from, part.last.min(to));
        repair_and_sync(client, vault, source, &former, days).await?;
        if asked && let Err(err) = sync(client, vault, source, Some(&former), days.0, days.1).await
        {
            eprintln!(
                "warning: could not load all prices of {}: {err:#}",
                former.raw
            );
        }
    }
}

/// Give up what [`repair`] moved out of the way and [`sync`] found no prices for.
fn forget_gone(vault: &Vault, repaired: &Repaired) -> Result<()> {
    for (id, range) in &repaired.moved {
        vault.forget_gone(id, KIND, *range)?;
    }
    Ok(())
}

/// [`repair`] the damaged months that touch the days `from` to `to`, and load them again whole.
async fn repair_and_sync(
    client: &BhavcopyClient,
    vault: &Vault,
    source: Source,
    wanted: &Wanted,
    (from, to): (NaiveDate, NaiveDate),
) -> Result<()> {
    let repaired = repair(client, vault, source, Some(wanted), from, to).await?;
    for (first, last) in &repaired.months {
        sync(client, vault, source, Some(wanted), *first, *last).await?;
    }
    forget_gone(vault, &repaired)
}

/// Bars for a backtest from an exchange's files, topped up when only the last weeks are
/// missing. Saved bars of up to `lead_ns` before `from` come with them, as far back as
/// they are without a hole: they only get a strategy ready, so nothing is downloaded for them.
pub async fn load_bars(
    source: Source,
    vault: &Vault,
    id: &InstrumentId,
    kind: SegmentKind,
    from: Option<i64>,
    to: Option<i64>,
    lead_ns: i64,
) -> Result<Vec<Bar>> {
    if kind != KIND {
        bail_invalid!("exchange files have daily bars only; use `--resolution 1d`");
    }
    let wanted = Wanted::new(source, id)?;
    let (start, end) = test_range(vault, &wanted, from, to)?;
    let pull = |from: NaiveDate| {
        format!(
            "stockwise vault pull {} --source {} --from {from}",
            id.symbol(),
            source.name()
        )
    };
    let Some(start) = start else {
        bail_invalid!(
            "no {} files saved for {id}; run `{}` first",
            source.name().to_uppercase(),
            pull(end - Days::new(365))
        );
    };
    let days: i64 = gaps(vault, source, Some(&wanted), start, end)?
        .iter()
        .map(|(a, b)| (*b - *a).num_days() + 1)
        .sum();
    if days > MAX_TOP_UP_DAYS {
        bail_invalid!(
            "{days} days of {} files are missing for {id}, one download each; run `{}` first",
            source.name().to_uppercase(),
            pull(start)
        );
    }
    let client = BhavcopyClient::new()?;
    // A test across the hole that a damaged month leaves would mislead, so a failure ends it here.
    repair_and_sync(&client, vault, source, &wanted, (start, end)).await?;
    let synced = sync(&client, vault, source, Some(&wanted), start, end).await;
    if source == Source::Bse {
        // Older ones are a job for `vault pull`, as with the prices.
        let recent = start.max(end - Days::new(MAX_TOP_UP_DAYS as u64));
        say_no_lists(load_nse_lists(&client, vault, recent, end).await);
    }
    // Without a first day, also what is saved under an earlier symbol.
    let start = from.map_or(wanted.file.first_day(), |_| start);
    load_former(
        &client,
        vault,
        source,
        &wanted,
        (start, end),
        from.is_some(),
    )
    .await?;
    let range = (day_ns(start), day_ns(end) + DAY_NS - 1);
    let lead_ns = if from.is_some() { lead_ns } else { 0 };
    let mut earliest = range.0.saturating_sub(lead_ns);
    if lead_ns > 0 {
        let before = (date_of(earliest), start - Days::new(1));
        // Without the bars before it the test still runs.
        if let Err(err) = repair_and_sync(&client, vault, source, &wanted, before).await {
            eprintln!("warning: {}", no_lead_text(id, range.0, &err));
            earliest = range.0;
        }
    }
    let Adjusted {
        mut bars,
        warnings,
        renamed,
        ..
    } = read_adjusted(vault, source, &wanted, id, earliest, range.1)?;
    bars.drain(..without_hole(&bars, range.0, KIND));
    for warning in &warnings {
        eprintln!("warning: {warning}");
    }
    let Some(last) = bars.last() else {
        synced?;
        return Err(source.lacks(id, " of that range"));
    };
    if let Err(err) = synced {
        eprintln!(
            "warning: could not refresh {id}, using saved bars up to {}: {err:#}",
            day_of(last.open_ts_ns)
        );
    }
    eprintln!(
        "note: {id} prices are from the official {} daily files",
        source.name().to_uppercase()
    );
    for text in &renamed {
        eprintln!("note: {id}: {text}");
    }
    Ok(bars)
}

/// Without NSE's lists the prices are still there, and [`read_adjusted`] says which days lack one.
fn say_no_lists(loaded: Result<()>) {
    clear_progress();
    if let Err(err) = loaded {
        eprintln!("warning: could not load all of NSE's lists of splits and bonuses: {err:#}");
    }
}

/// The JSON list of `segments`, each with the days that could not be loaded.
fn with_missing_days(segments: &[SegmentMeta], missing: &MissingDays) -> Result<String> {
    let mut rows = serde_json::to_value(segments)?;
    for row in rows.as_array_mut().into_iter().flatten() {
        row["missing_days"] = serde_json::to_value(&missing.days)?;
    }
    Ok(serde_json::to_string_pretty(&rows)?)
}

/// `stockwise vault pull --source` and `--market`. Without `symbol`, every share.
pub async fn pull(
    vault: &Vault,
    source: Source,
    symbol: Option<&str>,
    from: Option<&str>,
    to: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    pull_with(
        &BhavcopyClient::new()?,
        vault,
        source,
        symbol,
        from,
        to,
        format,
    )
    .await
}

async fn pull_with(
    client: &BhavcopyClient,
    vault: &Vault,
    source: Source,
    symbol: Option<&str>,
    from: Option<&str>,
    to: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    let id = symbol
        .map(|s| {
            symbols::resolve(s)
                .parse::<InstrumentId>()
                .with_context(|| format!("invalid symbol `{s}`"))
        })
        .transpose()?;
    let wanted = id.as_ref().map(|id| Wanted::new(source, id)).transpose()?;
    let (from, to) = date_range(from, to)?;
    let to = to
        .map_or_else(today_in_india, date_of)
        .min(today_in_india());
    let coverage_id = match &wanted {
        Some(wanted) => wanted.raw.clone(),
        None => source.whole_market()?,
    };
    let from = match from {
        Some(from) => date_of(from),
        // Carry on from the saved range, or start with a year.
        None => vault
            .coverage(&coverage_id, KIND)?
            .first()
            .map_or(to - Days::new(365), |r| date_of(r.0)),
    };
    let repaired = repair(client, vault, source, wanted.as_ref(), from, to).await?;
    // The damaged months come back whole, also when only a part of one was asked for.
    let (from, to) = repaired
        .months
        .iter()
        .fold((from, to), |(from, to), month| {
            (from.min(month.0), to.max(month.1))
        });
    let days: i64 = gaps(vault, source, wanted.as_ref(), from, to)?
        .iter()
        .map(|(a, b)| (*b - *a).num_days() + 1)
        .sum();
    if days > MAX_TOP_UP_DAYS {
        eprintln!(
            "note: up to {} trading days to download from {}, one file at a time; you can stop and run the same command again to carry on",
            days * 5 / 7,
            source.name().to_uppercase()
        );
    }
    let synced = sync(client, vault, source, wanted.as_ref(), from, to).await?;
    forget_gone(vault, &repaired)?;
    if source == Source::Bse {
        say_no_lists(load_nse_lists(client, vault, from, to).await);
    }
    if let Some(wanted) = &wanted {
        load_former(client, vault, source, wanted, (from, to), true).await?;
    }
    if synced.bad_rows > 0 {
        eprintln!("note: left out {} unreadable rows", synced.bad_rows);
    }
    let mut summary = format!(
        "read {} trading days of official {} files, {} bars",
        synced.sessions,
        source.name().to_uppercase(),
        synced.bars
    );
    let missing = MissingDays {
        symbol: source.name().to_uppercase(),
        days: dates(&missing_days(vault, source, wanted.as_ref(), from, to)?),
    };
    let (range_from, range_to) = (day_ns(from), day_ns(to) + DAY_NS - 1);
    if let (Some(id), Some(wanted)) = (&id, &wanted) {
        let Adjusted {
            bars,
            actions,
            warnings,
            renamed,
        } = read_adjusted(vault, source, wanted, id, range_from, range_to)?;
        for warning in &warnings {
            eprintln!("warning: {warning}");
        }
        let (Some(first), Some(last)) = (bars.first(), bars.last()) else {
            let range = format!(" from {from} to {to}; check the symbol");
            return Err(source.lacks(id, &range));
        };
        summary.push_str(&format!(
            "; vault has {} for {} from {} to {}, as traded",
            bars.len(),
            wanted.raw,
            day_of(first.open_ts_ns),
            day_of(last.open_ts_ns)
        ));
        if first.open_ts_ns > range_from + 7 * DAY_NS {
            eprintln!(
                "note: {id} is in the files from {} only; before that it was not listed or had another symbol",
                day_of(first.open_ts_ns)
            );
        }
        for text in &renamed {
            summary.push_str(&format!("\n{text}"));
        }
        for action in &actions {
            if let ActionEffect::Factor { num, den } = action.effect {
                summary.push_str(&format!(
                    "\n{}: earlier prices are multiplied by {num}/{den} when read",
                    action.ex_date
                ));
            }
        }
    }
    let periods = (
        from.format("%Y-%m").to_string(),
        to.format("%Y-%m").to_string(),
    );
    let mut segments = vault.list_segments(wanted.as_ref().map(|w| &w.raw))?;
    segments.retain(|s| {
        s.instrument.venue() == source.raw_venue()
            && s.kind == KIND
            && s.period >= periods.0
            && s.period <= periods.1
    });
    if wanted.is_none() && format == OutputFormat::Human {
        let shares: BTreeSet<_> = segments.iter().map(|s| &s.instrument).collect();
        summary.push_str(&format!(
            "; vault has {} {} shares in that range",
            shares.len(),
            source.name().to_uppercase()
        ));
        segments.clear();
    }
    if !missing.days.is_empty() {
        if format == OutputFormat::Human {
            summary.push_str(&format!("\nmissing: {}", missing.text()));
        } else {
            eprintln!("warning: {}", missing.text());
        }
    }
    if format == OutputFormat::Json && !missing.days.is_empty() {
        println!("{}", with_missing_days(&segments, &missing)?);
        return Ok(());
    }
    runtime::emit_segments(format, &segments, &summary)
}

#[cfg(test)]
#[path = "bhavcopy_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "bhavcopy/names_tests.rs"]
mod names_tests;
