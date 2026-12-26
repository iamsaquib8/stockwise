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
use stockwise_types::{Bar, InstrumentId};
use stockwise_vault::{SegmentKind, SegmentMeta, Vault};
use stockwise_venues::history::{self, Note, Reporter, start_of};
use stockwise_venues::{KeylessRouter, MarketFeed, OddBar, VenueError};

pub use history::Synced;
pub(crate) use history::{DAY_NS, day_of, missing, now_ns, warmup_lead_ns};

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
    /// `1d` or `1m`.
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

/// [`Terminal`] that keeps a last bar without an official close for the caller to report.
#[derive(Default)]
struct ForReport(Mutex<Option<Bar>>);

impl Reporter for ForReport {
    fn note(&self, note: Note<'_>) {
        match note {
            Note::Unofficial { bar } => {
                *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(bar.clone());
            }
            other => Terminal.note(other),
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
                    eprint!(
                        "\r{id}: downloading {resolution} bars from {} ",
                        day_of(from_ns)
                    );
                }
            }
            Note::Rewritten { id } => eprintln!(
                "\nnote: {id} prices changed at the venue (a split or a restatement); downloading its history again"
            ),
            Note::Truncated { id, first_ns } => eprintln!(
                "note: the venue no longer offers {id} bars before {}; older ones had the old prices and were removed",
                day_of(first_ns)
            ),
            Note::Finished => clear_progress(),
            Note::Stale { id, last_ns, error } => eprintln!(
                "warning: could not refresh {id}, using saved bars up to {}: {error:#}",
                day_of(last_ns)
            ),
            Note::NoLead { id, from_ns, error } => {
                eprintln!("warning: {}", history::no_lead_text(id, from_ns, error));
            }
            Note::Unofficial { bar } => eprintln!("note: {}", history::unofficial_text(bar)),
            Note::Odd { id, odd } => say_odd(id, odd),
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

/// Bars for a backtest from the exchange files or feed that was asked for, starting up to `lead_ns`
/// before `from`, and the last of them when its official close is not published yet. From exchange
/// files, the earlier ones are only the saved ones.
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
    bhavcopy::refuse_raw(id)?;
    let report = ForReport::default();
    let bars = match source {
        Some(source) => bhavcopy::load_bars(source, vault, id, kind, from, to, lead_ns).await?,
        None => {
            let range = (from, to);
            history::load_with_lead(feed, vault, id, kind, range, lead_ns, &report).await?
        }
    };
    Ok((
        bars,
        report.0.into_inner().unwrap_or_else(|e| e.into_inner()),
    ))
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
        if bar_kind(resolution)? != SegmentKind::Bars1d {
            bail_invalid!("exchange files have daily bars only; use `--resolution 1d`");
        }
        let pulled = bhavcopy::pull(vault, source, symbol, from, to, format).await;
        return symbols::suggest_from_files(pulled).await;
    }
    let Some(symbol) = symbol else {
        bail_invalid!("name a symbol, or a whole market with `--market`");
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
    (from, to): (Option<i64>, Option<i64>),
) -> Result<(Vec<SegmentMeta>, String)> {
    bhavcopy::refuse_raw(id)?;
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
            day_of(first.open_ts_ns),
            day_of(last.open_ts_ns)
        ));
        // A week of slack covers weekends and holidays at the start.
        if from.is_some_and(|f| first.open_ts_ns > f + 7 * DAY_NS) {
            eprintln!(
                "note: {id} data from the venue starts on {}, later than asked",
                day_of(first.open_ts_ns)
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
