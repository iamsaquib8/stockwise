//! Downloading bar history into the vault and loading it for backtests. The download itself is
//! [`stockwise_venues::history`]; this file words its messages.

use crate::cli::error::bail_invalid;
use crate::cli::symbol_file::SymbolFile;
use crate::cli::{OutputFormat, bhavcopy, own, runtime, symbols};
use anyhow::Result;
#[cfg(test)]
use rust_decimal_macros::dec;
use std::collections::BTreeSet;
use std::io::IsTerminal;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use stockwise_types::{Bar, InstrumentId};
use stockwise_vault::{SegmentKind, SegmentMeta, Vault};
use stockwise_venues::feeds::massive;
use stockwise_venues::frames::Known;
use stockwise_venues::history::{self, Note, Reporter, start_of};
use stockwise_venues::{Instead, KeylessRouter, MarketFeed, OddBar, TimeFrame, VenueError};

pub use history::Synced;
pub(crate) use history::{DAY_NS, day_of, missing, now_ns, range_of, session_date};

/// Which bars a command asked for, as typed.
#[derive(Debug, Clone)]
pub struct BarQuery {
    /// Instruments to load; empty for the default.
    pub symbols: Vec<String>,
    /// The file that names the instruments, instead of `symbols`.
    pub file: Option<SymbolFile>,
    /// First day, `YYYY-MM-DD`.
    pub from: Option<String>,
    /// Last day, `YYYY-MM-DD`.
    pub to: Option<String>,
    /// The name of a [`TimeFrame`].
    pub resolution: String,
    /// Exchange files to use instead of the default feed.
    pub source: Option<bhavcopy::Source>,
    /// The user's own prices instead of downloaded ones.
    pub own: bool,
}

impl BarQuery {
    /// The instruments as typed or from the file; empty for the default.
    pub fn chosen(&self) -> Vec<String> {
        match &self.file {
            Some(file) => file.ids().iter().map(ToString::to_string).collect(),
            None => self.symbols.clone(),
        }
    }

    /// Name of the source for machines, when it is not the default feed.
    pub fn source_name(&self) -> Option<&'static str> {
        if self.own {
            Some("own")
        } else {
            self.source.map(bhavcopy::Source::name)
        }
    }

    /// Why there are no dividends for the prices, when they are not from the default feed.
    pub fn no_dividends(&self) -> Option<String> {
        if self.own {
            return Some(format!("{} has none", own::LABEL));
        }
        let source = self.source?;
        Some(format!("the {} have none", source.label()))
    }

    /// Where the prices are from, for a reader, when it is not the default feed.
    pub fn source_label(&self) -> Option<&'static str> {
        if self.own {
            Some(own::LABEL)
        } else {
            self.source.map(bhavcopy::Source::label)
        }
    }
}

/// The vault series for a `--resolution` value.
pub fn bar_kind(resolution: &str) -> Result<SegmentKind> {
    match history::bar_kind(resolution) {
        Ok(kind) => Ok(kind),
        Err(message) => bail_invalid!("{message}"),
    }
}

/// The size of the bars to test on, for a `--resolution` value.
pub fn time_frame(resolution: &str) -> Result<TimeFrame> {
    match TimeFrame::parse(resolution) {
        Ok(frame) => Ok(frame),
        Err(message) => bail_invalid!("{message}"),
    }
}

/// `--from` and `--to` as inclusive UTC nanoseconds.
pub fn date_range(from: Option<&str>, to: Option<&str>) -> Result<(Option<i64>, Option<i64>)> {
    match history::date_range(from, to) {
        Ok(range) => Ok(range),
        Err(message) => bail_invalid!("{message}"),
    }
}

pub(crate) fn clear_progress() {
    if std::io::stderr().is_terminal() {
        eprint!("\r\x1b[K");
    }
}

/// How long a load goes on before the first line about it, and between two lines.
const FIRST_LINE: Duration = Duration::from_secs(5);
const NEXT_LINE: Duration = Duration::from_secs(10);

/// The place of a symbol among several, which is on the terminal. The line is cleared when this is
/// dropped, so also when loading is refused, fails or is stopped.
pub(super) struct Place(String);

impl Drop for Place {
    fn drop(&mut self) {
        clear_progress();
    }
}

/// Says on stderr how far a load of several symbols is. A terminal shows the place of each symbol on
/// one line that is replaced. Anything else gets a whole line now and then, and none when it is quick.
pub(super) struct Loading {
    /// What is loaded, such as "prices".
    what: &'static str,
    of: usize,
    begun: usize,
    terminal: bool,
    since: Instant,
    next_line: Duration,
}

impl Loading {
    pub(super) fn new(what: &'static str, of: usize) -> Self {
        Self::on(what, of, std::io::stderr().is_terminal())
    }

    fn on(what: &'static str, of: usize, terminal: bool) -> Self {
        Self {
            what,
            of,
            begun: 0,
            terminal,
            since: Instant::now(),
            next_line: FIRST_LINE,
        }
    }

    /// Say that `id` is next. The place that a terminal shows stays there until it is dropped.
    pub(super) fn next(&mut self, id: &InstrumentId) -> Option<Place> {
        let (place, line) = self.step(id, self.since.elapsed());
        if let Some(place) = &place {
            eprint!("\r\x1b[K{place}: loading {} ", self.what);
        }
        if let Some(line) = line {
            eprintln!("{line}");
        }
        place.map(Place)
    }

    /// The place of `id` for a terminal, or a line for anything else when one is due after `elapsed`.
    fn step(&mut self, id: &InstrumentId, elapsed: Duration) -> (Option<String>, Option<String>) {
        let ready = self.begun;
        self.begun += 1;
        if self.of < 2 {
            return (None, None);
        }
        if self.terminal {
            let id = id.to_string();
            let name = id.strip_prefix("AUTO:").unwrap_or(&id);
            return (Some(format!("{} of {}: {name}", self.begun, self.of)), None);
        }
        if elapsed < self.next_line {
            return (None, None);
        }
        self.next_line = elapsed + NEXT_LINE;
        let line = format!(
            "loading {}: {ready} of {} symbols are ready",
            self.what, self.of
        );
        (None, Some(line))
    }
}

/// What a command says at once before it loads the prices of `ids`.
pub(super) fn loading_text(ids: &[InstrumentId]) -> String {
    match ids {
        [id] => {
            let id = id.to_string();
            let name = id.strip_prefix("AUTO:").unwrap_or(&id);
            format!("loading the prices of {name}")
        }
        _ => format!("loading the prices of {} symbols", ids.len()),
    }
}

/// The line on a terminal while bars of `id` are downloaded. `place` is that of `id` among several.
fn downloading_text(
    place: Option<&str>,
    id: &InstrumentId,
    resolution: &str,
    from_ns: i64,
) -> String {
    let (name, from) = (id.to_string(), session_date(id, from_ns));
    format!(
        "{}: downloading {resolution} bars from {from}",
        place.unwrap_or(&name)
    )
}

/// Texts of `odd` that are not in `told` yet. `run` can load the same bars again and again.
fn news(id: &InstrumentId, odd: &[OddBar], told: &Mutex<BTreeSet<String>>) -> Vec<String> {
    let mut told = told.lock().unwrap_or_else(|e| e.into_inner());
    let mut texts = history::odd_texts(id, odd);
    texts.retain(|text| told.insert(text.clone()));
    texts
}

/// Name odd bars on stderr, the same ones once.
pub(crate) fn say_odd(id: &InstrumentId, odd: &[OddBar]) {
    static TOLD: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    let texts = news(id, odd, &TOLD);
    if !texts.is_empty() {
        clear_progress();
    }
    for text in texts {
        eprintln!("note: {text}");
    }
}

/// Words the notes on stderr.
pub(super) struct Terminal;

/// [`Terminal`] that keeps a last bar without an official close, and another source than usual, for the
/// caller to report.
#[derive(Default)]
struct ForReport {
    /// The refresh failed, and the saved bars have to do.
    stale: AtomicBool,
    unofficial: Mutex<Option<Bar>>,
    instead: Mutex<Option<Instead>>,
    place: Option<Place>,
}

impl Reporter for ForReport {
    fn note(&self, note: Note<'_>) {
        match (note, &self.place) {
            (Note::Unofficial { bar }, _) => {
                *self.unofficial.lock().unwrap_or_else(|e| e.into_inner()) = Some(bar.clone());
            }
            (Note::Instead { instead, .. }, _) => {
                *self.instead.lock().unwrap_or_else(|e| e.into_inner()) = Some(instead.clone());
            }
            (
                Note::Downloading {
                    id,
                    resolution,
                    from_ns,
                },
                Some(place),
            ) => {
                let text = downloading_text(Some(&place.0), id, resolution, from_ns);
                eprint!("\r\x1b[K{text} ");
            }
            (other, place) => {
                if matches!(other, Note::Stale { .. }) {
                    self.stale.store(true, Ordering::Relaxed);
                }
                if place.is_some() {
                    clear_progress();
                }
                Terminal.note(other);
            }
        }
    }

    fn warn(&self, text: &str) {
        Terminal.warn(text);
    }
}

impl Reporter for Terminal {
    fn note(&self, note: Note<'_>) {
        match note {
            Note::Downloading {
                id,
                resolution,
                from_ns,
            } => {
                if std::io::stderr().is_terminal() {
                    eprint!("\r{} ", downloading_text(None, id, resolution, from_ns));
                }
            }
            Note::Rewritten { id } => eprintln!(
                "\nnote: {id} prices changed at the venue (a split or a restatement); downloading its history again"
            ),
            Note::Truncated { id, first_ns } => eprintln!(
                "note: the venue no longer offers {id} bars before {}; older ones had the old prices and were removed",
                session_date(id, first_ns)
            ),
            Note::Finished => clear_progress(),
            Note::Stale { id, last_ns, error } => eprintln!(
                "warning: could not refresh {id}, using saved bars up to {}: {error:#}",
                session_date(id, last_ns)
            ),
            Note::NoLead { id, from_ns, error } => {
                eprintln!("warning: {}", history::no_lead_text(id, from_ns, error));
            }
            Note::Unofficial { bar } => eprintln!("note: {}", history::unofficial_text(bar)),
            Note::Odd { id, odd } => say_odd(id, odd),
            Note::Instead { instead, .. } => eprintln!("note: {}", instead.text()),
            Note::NotInstead { id, why } => {
                clear_progress();
                eprintln!("note: {}", history::not_instead_text(id, why));
            }
            Note::Waiting { id, wait } => {
                clear_progress();
                eprintln!("note: {}", history::waiting_text(id, wait));
            }
        }
    }

    fn warn(&self, text: &str) {
        clear_progress();
        eprintln!("warning: {text}");
    }
}

/// Download what the vault lacks of `[from, to]`.
pub async fn sync(
    feed: &dyn MarketFeed,
    vault: &Vault,
    id: &InstrumentId,
    kind: SegmentKind,
    from: i64,
    to: i64,
) -> Result<Synced> {
    let synced = history::sync(feed, vault, id, kind, from, to, &Terminal).await;
    clear_progress();
    synced
}

/// [`load_saved`] for bars of any size. Those that are not saved are built from the saved ones.
#[allow(clippy::too_many_arguments)]
pub(super) async fn load_frame(
    place: Option<Place>,
    source: Option<bhavcopy::Source>,
    feed: &dyn MarketFeed,
    vault: &Vault,
    id: &InstrumentId,
    frame: TimeFrame,
    from: Option<i64>,
    to: Option<i64>,
    lead_ns: i64,
) -> Result<Loaded> {
    ensure_frame(frame, id)?;
    let start = frame.base_from(vault, id, from, to)?;
    // Without a first day the strategy gets ready on the first bars there are.
    let lead_ns = if from.is_some() { lead_ns } else { 0 };
    let kind = frame.base();
    let mut loaded = load_saved(place, source, feed, vault, id, kind, start, to, lead_ns).await?;
    // Of exchange files only the saved ones come before the first day.
    let known = start.filter(|_| source.is_none());
    let mut known = Known::of(frame, known.map(|from| from.saturating_sub(lead_ns)), to);
    if loaded.instead.is_some() {
        // It has nothing older, so a first week can lack its first days.
        let oldest = massive::oldest_ns(now_ns());
        known.from = known.from.map(|from| from.max(oldest));
    }
    let known = loaded.known(known);
    loaded.bars = build(frame, loaded.bars, known)?;
    Ok(loaded)
}

/// Refuse a size whose bars cannot be built for `id`.
pub(super) fn ensure_frame(frame: TimeFrame, id: &InstrumentId) -> Result<()> {
    match frame.ensure(id) {
        Ok(()) => Ok(()),
        Err(message) => bail_invalid!("{message}"),
    }
}

/// [`TimeFrame::build`] for a command.
pub(super) fn build(frame: TimeFrame, bars: Vec<Bar>, known: Known) -> Result<Vec<Bar>> {
    match frame.build(bars, known) {
        Ok(bars) => Ok(bars),
        Err(message) => bail_invalid!("{message}"),
    }
}

/// Bars for a backtest from the exchange files or feed that was asked for, starting up to `lead_ns`
/// before `from`, and the last of them when its official close is not published yet. From exchange
/// files, the earlier ones are only the saved ones.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub async fn load_from(
    source: Option<bhavcopy::Source>,
    feed: &dyn MarketFeed,
    vault: &Vault,
    id: &InstrumentId,
    kind: SegmentKind,
    from: Option<i64>,
    to: Option<i64>,
    lead_ns: i64,
) -> Result<(Vec<Bar>, Option<Bar>)> {
    let loaded = load_saved(None, source, feed, vault, id, kind, from, to, lead_ns).await?;
    Ok((loaded.bars, loaded.unofficial))
}

/// What [`load_saved`] found.
pub(super) struct Loaded {
    pub(super) bars: Vec<Bar>,
    /// The last of them, when its official close is not published yet.
    pub(super) unofficial: Option<Bar>,
    /// Set when all of them are from another source than usual, or built from bars that are.
    pub(super) instead: Option<Instead>,
    /// Nobody could be asked for newer ones.
    stale: bool,
}

impl Loaded {
    /// `known` as far as these bars go.
    pub(super) fn known(&self, known: Known) -> Known {
        if self.stale {
            known.at_the_end_of(&self.bars)
        } else {
            known
        }
    }
}

/// Saved bars from the exchange files or feed that was asked for, starting up to `lead_ns` before `from`.
/// From exchange files, the earlier ones are only the saved ones. `place` is that of one of several
/// symbols, which [`Loading::next`] has shown.
#[allow(clippy::too_many_arguments)]
pub(super) async fn load_saved(
    place: Option<Place>,
    source: Option<bhavcopy::Source>,
    feed: &dyn MarketFeed,
    vault: &Vault,
    id: &InstrumentId,
    kind: SegmentKind,
    from: Option<i64>,
    to: Option<i64>,
    lead_ns: i64,
) -> Result<Loaded> {
    bhavcopy::refuse_raw(id)?;
    if let Some(source) = source {
        bhavcopy::ensure_enabled()?;
        // The files have notes and a progress line of their own.
        drop(place);
        let bars = bhavcopy::load_bars(source, vault, id, kind, from, to, lead_ns).await?;
        return Ok(Loaded {
            bars,
            unofficial: None,
            instead: None,
            stale: true,
        });
    }
    let report = ForReport {
        place,
        ..ForReport::default()
    };
    let range = (from, to);
    let bars = history::load_with_lead(feed, vault, id, kind, range, lead_ns, &report).await?;
    let (unofficial, instead) = (report.unofficial.into_inner(), report.instead.into_inner());
    Ok(Loaded {
        bars,
        unofficial: unofficial.unwrap_or_else(|e| e.into_inner()),
        instead: instead.unwrap_or_else(|e| e.into_inner()),
        stale: report.stale.into_inner(),
    })
}

/// Bars for a backtest: the saved ones, topped up first.
#[cfg(test)]
pub async fn load_bars(
    feed: &dyn MarketFeed,
    vault: &Vault,
    id: &InstrumentId,
    kind: SegmentKind,
    from: Option<i64>,
    to: Option<i64>,
) -> Result<Vec<Bar>> {
    history::load_bars(feed, vault, id, kind, from, to, &Terminal).await
}

/// `stockwise vault pull`.
pub(crate) async fn pull(
    vault: &Vault,
    symbol: Option<&str>,
    source: Option<bhavcopy::Source>,
    resolution: &str,
    from: Option<&str>,
    to: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    if let Some(source) = source {
        bhavcopy::ensure_enabled()?;
        if bar_kind(resolution)? != SegmentKind::Bars1d {
            bail_invalid!("exchange files have daily bars only; use `--resolution 1d`");
        }
        let pulled = bhavcopy::pull(vault, source, symbol, from, to, format).await;
        return symbols::suggest_from_files(pulled).await;
    }
    let Some(symbol) = symbol else {
        bail_invalid!("name a symbol, for example `stockwise vault pull AAPL`");
    };
    let id = symbols::parse(symbol)?;
    let kind = bar_kind(resolution)?;
    let range = date_range(from, to)?;
    let pulled = pull_one(&KeylessRouter::new()?, vault, &id, kind, range).await;
    let (segments, summary) = symbols::suggest(&id, pulled).await?;
    runtime::emit_segments(format, &segments, &summary)
}

/// `stockwise vault pull --file`. A symbol that fails does not stop the others, unless the connection does.
pub(crate) async fn pull_file(
    feed: &dyn MarketFeed,
    vault: &Vault,
    file: &SymbolFile,
    resolution: &str,
    from: Option<&str>,
    to: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    let kind = bar_kind(resolution)?;
    let range = date_range(from, to)?;
    let ids = file.ids();
    let (mut segments, mut pulled, mut first_error) = (Vec::new(), 0, None);
    for id in &ids {
        match pull_one(feed, vault, id, kind, range).await {
            Ok((new, summary)) => {
                if format == OutputFormat::Human {
                    println!("{summary}");
                }
                segments.extend(new);
                pulled += 1;
            }
            Err(e) => {
                let offline = is_offline(&e);
                let e = file.locate(e.context(id.to_string()));
                clear_progress();
                eprintln!("warning: {e:#}");
                first_error.get_or_insert(e);
                if offline {
                    break;
                }
            }
        }
    }
    if format != OutputFormat::Human {
        runtime::emit_segments(format, &segments, "")?;
    }
    let missing = ids.len() - pulled;
    match first_error {
        Some(e) => Err(e.context(format!(
            "{missing} of {} symbols were not downloaded",
            ids.len()
        ))),
        None => Ok(()),
    }
}

/// Whether the venue cannot be reached or wants a pause, so that the next symbol would fail too.
fn is_offline(err: &anyhow::Error) -> bool {
    err.chain().any(|e| {
        matches!(
            e.downcast_ref(),
            Some(
                VenueError::Disconnected(_)
                    | VenueError::Timeout(_)
                    | VenueError::RateLimited { .. }
            )
        )
    })
}

/// Download one symbol. The answer is what is saved of it, and a sentence about that.
async fn pull_one(
    feed: &dyn MarketFeed,
    vault: &Vault,
    id: &InstrumentId,
    kind: SegmentKind,
    range: (Option<i64>, Option<i64>),
) -> Result<(Vec<SegmentMeta>, String)> {
    bhavcopy::refuse_raw(id)?;
    let (from, to) = history::range_of(id, range);
    let end = to.unwrap_or_else(now_ns);
    let start = start_of(feed, vault, id, kind, from, end, &Terminal).await?;
    let synced = sync(feed, vault, id, kind, start, end.min(now_ns())).await;
    let synced = synced?;

    let bars = vault.read_bars(id, kind, start, end)?;
    let mut summary = format!("pulled {} new bars for {id}", synced.new_bars);
    if let (Some(first), Some(last)) = (bars.first(), bars.last()) {
        summary.push_str(&format!(
            "; vault has {} from {} to {}",
            bars.len(),
            session_date(id, first.open_ts_ns),
            session_date(id, last.open_ts_ns)
        ));
        // A week of slack covers weekends and holidays at the start.
        if from.is_some_and(|f| first.open_ts_ns > f + 7 * DAY_NS) {
            eprintln!(
                "note: {id} data from the venue starts on {}, later than asked",
                session_date(id, first.open_ts_ns)
            );
        }
    } else {
        eprintln!(
            "note: the venue has no finished {} bars for {id} in that range",
            if kind == SegmentKind::Bars1d {
                "1d"
            } else {
                "1m"
            }
        );
    }
    let segments: Vec<_> = vault
        .list_segments(Some(id))?
        .into_iter()
        .filter(|s| s.kind == kind)
        .collect();
    Ok((segments, summary))
}

#[cfg(test)]
#[path = "history_tests.rs"]
mod tests;
