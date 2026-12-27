//! `vault check`: what is missing or odd in the saved daily prices. It only reads, and it does not even
//! open the vault, because that can change it: see [`Saved`].
//!
//! StockWise has no calendar of holidays. A day counts as missing only when another saved symbol of the
//! same market traded on it.

mod show;
#[cfg(test)]
mod tests;

use crate::cli::error::bail_invalid;
use crate::cli::report::short;
use crate::cli::symbol_file::SymbolFile;
use crate::cli::{OutputFormat, paper, symbols};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Datelike, Days, NaiveDate, Utc, Weekday};
use rust_decimal::Decimal;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};
use stockwise_bus::hours;
use stockwise_engine::{benchmark::total_return_index, price_jumped};
use stockwise_types::{Bar, InstrumentId, exchange_suffix, private_fs};
use stockwise_vault::{Catalog, SegmentKind, SegmentMeta, VaultError, read_bars_segment};

/// For this many days after a day without a price, downloads ask for it again.
const ASKED_AGAIN_DAYS: u64 = 7;
/// No stock market stays closed for longer. After such a pause another price proves no split.
const LONGEST_PAUSE_DAYS: i64 = 10;

/// `vault check` as typed.
#[derive(Debug, Clone, clap::Args)]
pub struct CheckArgs {
    /// Symbol to check. Without it, everything that is saved.
    symbol: Option<String>,
    /// Check the symbols in this text file: one on each line, or several with commas.
    #[arg(long, value_name = "LIST", conflicts_with = "symbol")]
    file: Option<PathBuf>,
    /// Check the prices from your own files instead.
    #[arg(long)]
    own: bool,
}

/// What was found, for all output formats.
#[derive(Debug, Serialize)]
struct Report {
    /// `downloaded` or `own`.
    source: &'static str,
    symbols: Vec<Checked>,
    /// Symbols of the list without daily prices.
    not_saved: Vec<String>,
}

/// The saved daily prices of one symbol.
#[derive(Debug, Serialize)]
struct Checked {
    #[serde(serialize_with = "as_text")]
    instrument: InstrumentId,
    first_day: Option<NaiveDate>,
    last_day: Option<NaiveDate>,
    days: usize,
    /// How many other symbols of the same market have prices from the same time.
    compared_with: usize,
    /// Days without a price on which others traded. For coins every day without one.
    missing_days: Vec<Missing>,
    /// Weekdays without a price from a time for which nothing else is saved.
    weekdays_not_compared: usize,
    jumps: Vec<Jump>,
    /// Empty for an index, and when no day has a volume.
    days_without_volume: Vec<NaiveDate>,
    has_volume: bool,
    ends_early: Option<EndsEarly>,
    unreadable_months: Vec<Unreadable>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct Missing {
    day: NaiveDate,
    /// How many others traded that day.
    traded: usize,
    /// How many others have prices from before and after it, or from that day.
    compared: usize,
    /// So new that a download asks for it again.
    recent: bool,
}

/// Two closes, one after the other, that are as far apart as after a split.
#[derive(Debug, Clone, PartialEq, Serialize)]
struct Jump {
    before: NaiveDate,
    day: NaiveDate,
    change_percent: Decimal,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct EndsEarly {
    others_last_day: NaiveDate,
    /// Days after the last price on which others traded.
    days: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct Unreadable {
    /// UTC month, `YYYY-MM`.
    month: String,
    reason: String,
}

fn as_text<S: serde::Serializer>(id: &InstrumentId, to: S) -> Result<S::Ok, S::Error> {
    to.collect_str(id)
}

impl Checked {
    fn is_clean(&self) -> bool {
        self.missing_days.is_empty()
            && self.jumps.is_empty()
            && self.days_without_volume.is_empty()
            && self.ends_early.is_none()
            && self.unreadable_months.is_empty()
    }
}

/// Execute `stockwise vault check`.
pub fn run(args: &CheckArgs, format: OutputFormat) -> Result<()> {
    let asked = match (&args.symbol, &args.file) {
        (Some(typed), _) => Some(vec![
            symbols::settle_offline(typed, symbols::chooser(format))?.0,
        ]),
        (None, Some(list)) => Some(SymbolFile::read(list)?.ids()),
        (None, None) => None,
    };
    let today = Utc::now().date_naive();
    let report = check(&paper::vault_dir(), asked.as_deref(), args.own, today)?;
    if let (Some(_), Some(id)) = (&args.symbol, report.not_saved.first()) {
        let id = short(id);
        if args.own {
            bail_invalid!(
                "you have no daily prices of {id} of your own; `stockwise vault ls --own` lists what you loaded"
            );
        }
        bail_invalid!(
            "no daily prices of {id} are saved; `stockwise vault pull {id}` downloads them"
        );
    }
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        OutputFormat::Csv => print!("{}", show::csv(&report)),
        OutputFormat::Human => print!("{}", show::human(&report)),
    }
    Ok(())
}

/// Check the symbols `asked` for, or all, in the vault at `root` or among the user's `own` prices in it.
fn check(
    root: &Path,
    asked: Option<&[InstrumentId]>,
    own: bool,
    today: NaiveDate,
) -> Result<Report> {
    let mut downloaded = Saved::look(root)?;
    let mut theirs = if own {
        Saved::look(&root.join("own"))?
    } else {
        None
    };
    // Downloaded prices of a market also show on which days the user's own file has a hole.
    let (saved, others) = if own {
        (&mut theirs, &mut downloaded)
    } else {
        (&mut downloaded, &mut theirs)
    };
    let all: BTreeSet<InstrumentId> = saved
        .iter()
        .flat_map(|s| s.series.keys().cloned())
        .collect();
    let (ids, not_saved): (Vec<_>, Vec<_>) = match asked {
        Some(asked) => asked.iter().cloned().partition(|id| all.contains(id)),
        None => (all.into_iter().collect(), Vec::new()),
    };
    let chosen: BTreeSet<&InstrumentId> = ids.iter().collect();

    let wanted: BTreeSet<Market> = ids.iter().filter_map(market).collect();
    let mut markets: BTreeMap<Market, Traded> = BTreeMap::new();
    let mut found = BTreeMap::new();
    for (saved, is_checked) in [(saved, true), (others, false)] {
        let Some(saved) = saved else { continue };
        for id in saved.series.keys() {
            let market = market(id).filter(|m| wanted.contains(m));
            let is_asked = is_checked && chosen.contains(id);
            if market.is_none() && !is_asked {
                continue;
            }
            let series = saved.read(id)?;
            if let Some(market) = market {
                markets.entry(market).or_default().add(&series);
            }
            if is_asked {
                found.insert(id.clone(), series);
            }
        }
    }
    let nothing = Traded::default();
    let symbols = ids.iter().filter_map(|id| {
        let traded = market(id).and_then(|m| markets.get(&m));
        Some(compare(
            id,
            found.remove(id)?,
            traded.unwrap_or(&nothing),
            today,
        ))
    });
    Ok(Report {
        source: if own { "own" } else { "downloaded" },
        symbols: symbols.collect(),
        not_saved: not_saved.iter().map(ToString::to_string).collect(),
    })
}

/// Symbols that trade on the same days.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Market {
    Coins,
    /// NSE and BSE have the same holidays.
    India,
    /// So have NYSE and Nasdaq, and a US symbol does not say which one it is from.
    Us,
    /// By the suffix of its symbols, such as `L`.
    Exchange(String),
}

/// `None` when the symbol does not say where it trades, such as `^FTSE` or `GC=F`.
fn market(id: &InstrumentId) -> Option<Market> {
    let with_dividends = total_return_index("^GSPC");
    if id.is_crypto_pair() {
        Some(Market::Coins)
    } else if id.is_indian_market() {
        Some(Market::India)
    } else if id.is_us_listing() || with_dividends == Some(id.symbol()) {
        Some(Market::Us)
    } else {
        let after_dot = || Some(id.symbol().rsplit_once('.')?.1);
        let suffix = exchange_suffix(id.venue()).or_else(after_dot)?;
        Some(Market::Exchange(suffix.to_string()))
    }
}

fn is_index(id: &InstrumentId) -> bool {
    id.symbol().starts_with('^')
}

fn is_weekday(day: NaiveDate) -> bool {
    !matches!(day.weekday(), Weekday::Sat | Weekday::Sun)
}

/// The days of one market.
#[derive(Debug, Default)]
struct Traded {
    /// How many symbols traded on each day.
    on: BTreeMap<NaiveDate, usize>,
    /// First and last day of each symbol.
    spans: Vec<(NaiveDate, NaiveDate)>,
}

impl Traded {
    fn add(&mut self, series: &Series) {
        for day in &series.traded {
            *self.on.entry(*day).or_default() += 1;
        }
        self.spans.extend(series.span());
    }

    /// How many symbols have prices from some time in `from..=to`.
    fn covering(&self, from: NaiveDate, to: NaiveDate) -> usize {
        let covers = |(first, last): &&(NaiveDate, NaiveDate)| *first <= to && from <= *last;
        self.spans.iter().filter(covers).count()
    }
}

/// What the prices of one symbol say on their own.
#[derive(Debug, Default)]
struct Series {
    /// Every day with a price, the oldest first.
    days: Vec<NaiveDate>,
    /// Those on which the symbol surely traded.
    traded: Vec<NaiveDate>,
    jumps: Vec<Jump>,
    without_volume: Vec<NaiveDate>,
    unreadable: Vec<Unreadable>,
}

impl Series {
    fn of(id: &InstrumentId, mut bars: Vec<Bar>, unreadable: Vec<Unreadable>) -> Self {
        bars.sort_by_key(|bar| bar.open_ts_ns);
        let mut series = Self {
            unreadable,
            ..Self::default()
        };
        let mut before: Option<(NaiveDate, &Bar)> = None;
        for bar in &bars {
            let day = hours::session_date(id, bar.open_ts_ns);
            if series.days.last() != Some(&day) {
                series.days.push(day);
            }
            let has_volume = bar.volume > Decimal::ZERO;
            if !has_volume {
                series.without_volume.push(day);
            }
            // Yahoo lists some Indian holidays as a day with yesterday's price and no volume. Such a
            // day proves nothing about others.
            let moved = bar.high != bar.low || before.is_some_and(|(_, b)| b.close != bar.close);
            if has_volume || moved {
                series.traded.push(day);
            }
            if let Some((day_before, last)) = before {
                // A split changes the price while the market is closed. A share that crashed during the
                // day opened near its last close.
                let is_jump = !is_index(id)
                    && (day - day_before).num_days() <= LONGEST_PAUSE_DAYS
                    && price_jumped(last.close, bar.open)
                    && price_jumped(last.close, bar.close);
                if is_jump {
                    series.jumps.push(Jump {
                        before: day_before,
                        day,
                        change_percent: change_percent(last, bar),
                    });
                }
            }
            before = Some((day, bar));
        }
        series.traded.dedup();
        series.without_volume.dedup();
        series
    }

    fn span(&self) -> Option<(NaiveDate, NaiveDate)> {
        Some((*self.days.first()?, *self.days.last()?))
    }
}

fn change_percent(before: &Bar, now: &Bar) -> Decimal {
    let (before, now) = (before.close.as_decimal(), now.close.as_decimal());
    now.checked_div(before)
        .and_then(|ratio| (ratio - Decimal::ONE).checked_mul(Decimal::ONE_HUNDRED))
        .unwrap_or(Decimal::MAX)
        .round_dp(1)
        .normalize()
}

/// What the days on which others `traded` say about `series`. They include its own.
fn compare(id: &InstrumentId, series: Series, traded: &Traded, today: NaiveDate) -> Checked {
    let is_coin = id.is_crypto_pair();
    let has_volume = series.without_volume.len() < series.days.len();
    let mut out = Checked {
        instrument: id.clone(),
        first_day: series.days.first().copied(),
        last_day: series.days.last().copied(),
        days: series.days.len(),
        compared_with: 0,
        missing_days: Vec::new(),
        weekdays_not_compared: 0,
        jumps: series.jumps,
        days_without_volume: Vec::new(),
        has_volume,
        ends_early: None,
        unreadable_months: series.unreadable,
    };
    if has_volume && !is_index(id) {
        out.days_without_volume = series.without_volume;
    }
    let (Some(first), Some(last)) = (out.first_day, out.last_day) else {
        return out;
    };
    // Without the symbol itself. One that does not say where it trades is not among them.
    let others = |from, to| traded.covering(from, to).saturating_sub(1);
    out.compared_with = others(first, last);

    let recent = today.checked_sub_days(Days::new(ASKED_AGAIN_DAYS));
    let saved: BTreeSet<NaiveDate> = series.days.into_iter().collect();
    let lost: BTreeSet<String> = out
        .unreadable_months
        .iter()
        .map(|m| m.month.clone())
        .collect();
    let expected = |day: NaiveDate| {
        (is_coin || is_weekday(day)) && (lost.is_empty() || !lost.contains(&utc_month(id, day)))
    };
    for day in first.iter_days().take_while(|day| *day < last) {
        if saved.contains(&day) || !expected(day) {
            continue;
        }
        let on_day = traded.on.get(&day).copied().unwrap_or_default();
        let compared = others(day, day);
        if on_day > 0 || is_coin {
            out.missing_days.push(Missing {
                day,
                traded: on_day,
                compared,
                recent: recent.is_some_and(|recent| day > recent),
            });
        } else if compared == 0 {
            out.weekdays_not_compared += 1;
        }
    }

    let after = (Bound::Excluded(last), Bound::Unbounded);
    let later = traded.on.range(after).map(|(day, _)| *day);
    let later: Vec<NaiveDate> = later.filter(|day| expected(*day)).collect();
    out.ends_early = later.last().map(|newest| EndsEarly {
        others_last_day: *newest,
        days: later.len(),
    });
    out
}

/// The month whose file has the price of `day`.
fn utc_month(id: &InstrumentId, day: NaiveDate) -> String {
    let number = i64::from(day.to_epoch_days());
    // Sydney opens the evening before in UTC.
    let open = hours::session_ns(id, number)
        .map_or_else(|| hours::day_start_ns(id, number), |session| session.start);
    DateTime::from_timestamp_nanos(open)
        .format("%Y-%m")
        .to_string()
}

/// The daily prices of a vault, for somebody who must not change it.
///
/// [`stockwise_vault::Vault::open`] creates missing folders, brings the index of an older version up to
/// date and merges the names of a share. SQLite leaves files of its own beside an index that it only
/// reads. So this reads a copy of the index, in a folder that goes away again.
struct Saved {
    root: PathBuf,
    /// The files of each symbol.
    series: BTreeMap<InstrumentId, Vec<SegmentMeta>>,
    scratch: Scratch,
}

impl Saved {
    /// `None` when nothing was ever saved at `root`.
    fn look(root: &Path) -> Result<Option<Self>> {
        let index = root.join("catalog.db");
        // SQLite keeps the newest changes beside the file itself, not beside a link to it.
        let index = match index.canonicalize() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            found => found.with_context(|| format!("cannot read {}", index.display()))?,
        };
        let scratch = Scratch::new()?;
        let copy = scratch.0.join("catalog.db");
        copy_index(&index, &copy)?;
        let listed = Catalog::open(&copy)
            .and_then(|catalog| catalog.list_segments(None))
            .with_context(|| format!("cannot read {}", index.display()))?;

        // An older version could save a share under several names. They are merged when the vault is
        // opened, and the files under the other names stay. So those count only until then.
        let mut names: BTreeMap<InstrumentId, BTreeMap<String, Vec<SegmentMeta>>> = BTreeMap::new();
        for meta in listed {
            if meta.kind == SegmentKind::Bars1d {
                let id = meta.instrument.canonical();
                let name = meta.instrument.to_string();
                let files = names.entry(id).or_default().entry(name).or_default();
                files.push(meta);
            }
        }
        let series = names.into_iter().filter_map(|(id, mut names)| {
            let longest =
                |files: &Vec<SegmentMeta>| files.iter().map(|f| f.record_count).sum::<u64>();
            let files = names.remove(&id.to_string());
            let files = files.or_else(|| names.into_values().max_by_key(longest))?;
            Some((id, files))
        });
        Ok(Some(Self {
            root: root.to_path_buf(),
            series: series.collect(),
            scratch,
        }))
    }

    fn read(&self, id: &InstrumentId) -> Result<Series> {
        let (mut bars, mut unreadable) = (Vec::new(), Vec::new());
        for meta in self.series.get(id).into_iter().flatten() {
            match self.read_month(id, &meta.rel_path) {
                Ok(month) => bars.extend(month),
                Err(e) => unreadable.push(Unreadable {
                    month: meta.period.clone(),
                    reason: e.to_string(),
                }),
            }
        }
        Ok(Series::of(id, bars, unreadable))
    }

    fn read_month(&self, id: &InstrumentId, rel_path: &str) -> Result<Vec<Bar>, VaultError> {
        let inside = |part| matches!(part, Component::Normal(_));
        if !Path::new(rel_path).components().all(inside) {
            return Err(VaultError::InvalidPath {
                path: rel_path.to_string(),
            });
        }
        let path = self.root.join(rel_path);
        // Reading a file that others may read, as an older version left it, takes that right away
        // from them. That is a change too, so such a file is read from a copy.
        if is_open_to_others(&path)
            && let Ok(bytes) = std::fs::read(&path)
        {
            let copy = self.scratch.0.join("month.swv");
            if private_fs::write(&copy, &bytes).is_ok() {
                return read_bars_segment(&copy, id);
            }
        }
        read_bars_segment(&path, id)
    }
}

#[cfg(unix)]
fn is_open_to_others(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|file| file.permissions().mode() & 0o077 != 0)
}

#[cfg(not(unix))]
fn is_open_to_others(_: &Path) -> bool {
    false
}

/// A folder of this process, deleted with this value.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Self> {
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let since_1970 = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        let name = format!(
            "stockwise-check-{}-{}-{}",
            std::process::id(),
            since_1970.unwrap_or_default().as_nanos(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        );
        let folder = std::env::temp_dir().join(name);
        // Fails when somebody else made it. The files in it are readable only by their owner.
        std::fs::create_dir(&folder)
            .with_context(|| format!("cannot create the temporary folder {}", folder.display()))?;
        Ok(Self(folder))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Copy the SQLite file `from` with the changes that are still beside it in its `-wal` file. A program
/// that saves prices at the same time changes one of the two, and then they are copied again.
fn copy_index(from: &Path, to: &Path) -> Result<()> {
    let beside = |path: &Path| {
        let mut wal = path.as_os_str().to_owned();
        wal.push("-wal");
        PathBuf::from(wal)
    };
    let (wal, wal_copy) = (beside(from), beside(to));
    let state = |path: &Path| {
        let file = std::fs::metadata(path).ok()?;
        Some((file.len(), file.modified().ok()?))
    };
    let read = |path: &Path| match std::fs::read(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        read => read.map(Some),
    };
    let cannot = || format!("cannot read {}", from.display());
    for _ in 0..40 {
        let before = (state(from), state(&wal));
        let main = read(from).with_context(cannot)?;
        let changes = read(&wal).with_context(cannot)?;
        if let Some(main) = main
            && before == (state(from), state(&wal))
        {
            let write = |path: &Path, bytes: &[u8]| {
                private_fs::write(path, bytes)
                    .with_context(|| format!("cannot write {}", path.display()))
            };
            write(to, &main)?;
            return changes.map_or(Ok(()), |changes| write(&wal_copy, &changes));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    bail!("another program is saving prices right now; try again when it is done")
}
