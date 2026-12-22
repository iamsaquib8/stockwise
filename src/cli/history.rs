//! Downloading bar history into the vault and loading it for backtests.

use crate::cli::error::bail_invalid;
use crate::cli::{OutputFormat, bhavcopy, runtime, symbols};
use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::BTreeMap;
use std::io::IsTerminal;
use stockwise_types::{Bar, InstrumentId};
use stockwise_vault::{SegmentKind, Vault, series_key};
use stockwise_venues::{KeylessRouter, MarketFeed};

pub(crate) const DAY_NS: i64 = 86_400 * 1_000_000_000;
const HOUR_NS: i64 = 3_600 * 1_000_000_000;

/// Which bars a command asked for, as typed.
#[derive(Debug, Clone)]
pub struct BarQuery {
    /// Instruments to load; empty for the default.
    pub symbols: Vec<String>,
    /// First day, `YYYY-MM-DD`.
    pub from: Option<String>,
    /// Last day, `YYYY-MM-DD`.
    pub to: Option<String>,
    /// `1d` or `1m`.
    pub resolution: String,
    /// Exchange files to use instead of the default feed.
    pub source: Option<bhavcopy::Source>,
}

/// What [`sync`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Synced {
    /// Bars the vault did not have before.
    pub new_bars: usize,
    /// The venue's prices no longer matched the saved ones, so the series was replaced.
    pub redownloaded: bool,
}

/// The vault series for a `--resolution` value.
pub fn bar_kind(resolution: &str) -> Result<SegmentKind> {
    match resolution.trim().to_ascii_lowercase().as_str() {
        "1m" => Ok(SegmentKind::Bars1m),
        "1d" | "d" => Ok(SegmentKind::Bars1d),
        other => bail_invalid!("unsupported vault bar resolution `{other}`: expected `1m` or `1d`"),
    }
}

/// `--from` and `--to` as inclusive UTC nanoseconds.
pub fn date_range(from: Option<&str>, to: Option<&str>) -> Result<(Option<i64>, Option<i64>)> {
    let parse = |raw: &str| -> Result<i64> {
        let Ok(date) = NaiveDate::parse_from_str(raw.trim(), "%Y-%m-%d") else {
            bail_invalid!("invalid date `{raw}` (expected YYYY-MM-DD)");
        };
        date.and_hms_opt(0, 0, 0)
            .and_then(|t| t.and_utc().timestamp_nanos_opt())
            .context("date out of range")
    };
    let from = from.map(parse).transpose()?;
    let to = to.map(parse).transpose()?.map(|t| t + DAY_NS - 1);
    if let (Some(a), Some(b)) = (from, to)
        && a > b
    {
        bail_invalid!("`--from` is after `--to`");
    }
    Ok((from, to))
}

pub(crate) fn day_of(ts_ns: i64) -> String {
    DateTime::from_timestamp_nanos(ts_ns)
        .date_naive()
        .to_string()
}

pub(crate) fn now_ns() -> i64 {
    stockwise_venues::http::now_ts_ns()
}

/// The start to use: the one asked for, else what is already saved, else a default.
fn start_of(
    vault: &Vault,
    id: &InstrumentId,
    kind: SegmentKind,
    from: Option<i64>,
    end: i64,
) -> Result<i64> {
    if let Some(from) = from {
        return Ok(from);
    }
    let saved = vault.read_bars(id, kind, i64::MIN, i64::MAX)?;
    let covered = vault.coverage(id, kind)?;
    let first = saved
        .first()
        .map(|b| b.open_ts_ns)
        .into_iter()
        .chain(covered.first().map(|r| r.0))
        .min();
    let lookback = if kind == SegmentKind::Bars1m {
        7
    } else {
        1_826
    };
    Ok(first
        .filter(|f| *f <= end)
        .unwrap_or(end - lookback * DAY_NS))
}

/// Parts of `[from, to]` that `covered` (ascending, disjoint) does not include.
pub(crate) fn missing(covered: &[(i64, i64)], from: i64, to: i64) -> Vec<(i64, i64)> {
    let mut gaps = Vec::new();
    let mut next = from;
    for &(a, b) in covered {
        if b < next || a > to {
            continue;
        }
        if a > next {
            gaps.push((next, a - 1));
        }
        next = b.saturating_add(1);
    }
    if next <= to {
        gaps.push((next, to));
    }
    gaps
}

/// One stretch to request: daily history fits a year in few requests, minutes do not.
fn page_ns(kind: SegmentKind) -> i64 {
    if kind == SegmentKind::Bars1m {
        DAY_NS
    } else {
        300 * DAY_NS
    }
}

/// How far a download reaches back into saved bars, to notice rewritten prices.
fn overlap_ns(kind: SegmentKind) -> i64 {
    if kind == SegmentKind::Bars1m {
        HOUR_NS
    } else {
        7 * DAY_NS
    }
}

/// A split rescales every saved close. One odd bar is a venue correction.
fn rescaled(saved: &BTreeMap<i64, Decimal>, kind: SegmentKind, fetched: &[Bar]) -> bool {
    let mut compared = 0;
    let mut differing = 0;
    for bar in fetched {
        if let Some(old) = saved.get(&series_key(kind, bar.open_ts_ns)) {
            compared += 1;
            if (bar.close.as_decimal() - *old).abs() > *old * dec!(0.005) {
                differing += 1;
            }
        }
    }
    differing >= compared.min(2) && differing > 0
}

async fn fetch_page(
    feed: &dyn MarketFeed,
    id: &InstrumentId,
    kind: SegmentKind,
    from: i64,
    to: i64,
) -> Result<Vec<Bar>> {
    let resolution = if kind == SegmentKind::Bars1m {
        "1m"
    } else {
        "1d"
    };
    if std::io::stderr().is_terminal() {
        eprint!(
            "\r{id}: downloading {resolution} bars from {} ",
            day_of(from)
        );
    }
    feed.fetch_bars_between(id, resolution, from, to)
        .await
        .map_err(|e| {
            let hint = symbols::not_found_hint(id, &e);
            anyhow::Error::new(e)
                .context(format!("failed to fetch {resolution} bars for {id}{hint}"))
        })
}

/// What of `[from, to]` is now known. A venue can be late with a recent bar, so near
/// the present only what was actually returned counts.
fn settled(from: i64, to: i64, bars: &[Bar]) -> (i64, i64) {
    if to < now_ns() - 7 * DAY_NS {
        return (from, to);
    }
    let last = bars.last().map_or(from - 1, |b| b.open_ts_ns);
    (from, last.min(to))
}

/// Download what the vault lacks of `[from, to]`, saving page by page so that an
/// interrupted run carries on where it stopped.
pub async fn sync(
    feed: &dyn MarketFeed,
    vault: &Vault,
    id: &InstrumentId,
    kind: SegmentKind,
    from: i64,
    to: i64,
) -> Result<Synced> {
    let mut report = Synced::default();
    let saved_bars = vault.read_bars(id, kind, i64::MIN, i64::MAX)?;
    // The newest saved bar may have been saved while still forming, so it proves nothing.
    let saved: BTreeMap<i64, Decimal> = saved_bars
        .iter()
        .take(saved_bars.len().saturating_sub(1))
        .map(|b| (series_key(kind, b.open_ts_ns), b.close.as_decimal()))
        .collect();
    let mut known: std::collections::BTreeSet<i64> = saved_bars
        .iter()
        .map(|b| series_key(kind, b.open_ts_ns))
        .collect();
    for (gap_from, gap_to) in missing(&vault.coverage(id, kind)?, from, to) {
        // Reach into saved bars on either side so the prices can be compared.
        let pad = overlap_ns(kind);
        let mut start = if saved_bars.first().is_some_and(|b| b.open_ts_ns < gap_from) {
            gap_from - pad
        } else {
            gap_from
        };
        let end = if saved_bars.last().is_some_and(|b| b.open_ts_ns > gap_to) {
            gap_to.saturating_add(pad)
        } else {
            gap_to
        };
        while start <= end {
            let stop = start.saturating_add(page_ns(kind) - 1).min(end);
            let bars = fetch_page(feed, id, kind, start, stop).await?;
            if rescaled(&saved, kind, &bars) {
                let first = saved_bars.first().map_or(from, |b| b.open_ts_ns);
                return redownload(feed, vault, id, kind, first.min(from)).await;
            }
            vault.write_bars(id, kind, &bars)?;
            report.new_bars += bars
                .iter()
                .filter(|b| known.insert(series_key(kind, b.open_ts_ns)))
                .count();
            let (a, b) = settled(start, stop, &bars);
            vault.add_coverage(id, kind, a, b)?;
            start = stop + 1;
        }
    }
    Ok(report)
}

/// Replace a whole series. Everything is fetched before the old bars are dropped, so
/// an interrupted run leaves them as they were and tries again.
async fn redownload(
    feed: &dyn MarketFeed,
    vault: &Vault,
    id: &InstrumentId,
    kind: SegmentKind,
    from: i64,
) -> Result<Synced> {
    eprintln!(
        "\nnote: {id} prices changed at the venue (a split or a restatement); downloading its history again"
    );
    let to = now_ns();
    let mut bars = Vec::new();
    let mut start = from;
    while start <= to {
        let stop = start.saturating_add(page_ns(kind) - 1).min(to);
        bars.extend(fetch_page(feed, id, kind, start, stop).await?);
        start = stop + 1;
    }
    let old = vault.read_bars(id, kind, i64::MIN, i64::MAX)?;
    let (Some(first), Some(old_first)) = (bars.first(), old.first()) else {
        anyhow::bail!("{id}: the venue returned no bars, so the saved ones were kept");
    };
    if first.open_ts_ns > old_first.open_ts_ns + 7 * DAY_NS {
        eprintln!(
            "note: the venue no longer offers {id} bars before {}; older ones had the old prices and were removed",
            day_of(first.open_ts_ns)
        );
    }
    vault.remove_series(id, kind)?;
    vault.write_bars(id, kind, &bars)?;
    let (a, b) = settled(from, to, &bars);
    vault.add_coverage(id, kind, a, b)?;
    Ok(Synced {
        new_bars: bars.len(),
        redownloaded: true,
    })
}

pub(crate) fn clear_progress() {
    if std::io::stderr().is_terminal() {
        eprint!("\r\x1b[K");
    }
}

/// Bars for a backtest from the exchange files or feed that was asked for.
pub async fn load_from(
    source: Option<bhavcopy::Source>,
    feed: &dyn MarketFeed,
    vault: &Vault,
    id: &InstrumentId,
    kind: SegmentKind,
    from: Option<i64>,
    to: Option<i64>,
) -> Result<Vec<Bar>> {
    bhavcopy::refuse_raw(id)?;
    match source {
        Some(source) => bhavcopy::load_bars(source, vault, id, kind, from, to).await,
        None => load_bars(feed, vault, id, kind, from, to).await,
    }
}

/// Bars for a backtest: the saved ones, topped up first. A failed download is only a
/// warning while the vault still has something to work with.
pub async fn load_bars(
    feed: &dyn MarketFeed,
    vault: &Vault,
    id: &InstrumentId,
    kind: SegmentKind,
    from: Option<i64>,
    to: Option<i64>,
) -> Result<Vec<Bar>> {
    let end = to.unwrap_or_else(now_ns);
    let start = start_of(vault, id, kind, from, end)?;
    let synced = sync(feed, vault, id, kind, start, end.min(now_ns())).await;
    clear_progress();
    let mut bars = vault.read_bars(id, kind, start, end)?;
    bars.retain(|b| b.close_ts_ns <= now_ns());
    if let Err(err) = synced {
        if bars.is_empty() {
            return Err(err.context("no local vault bars"));
        }
        eprintln!(
            "warning: could not refresh {id}, using saved bars up to {}: {err:#}",
            day_of(bars[bars.len() - 1].open_ts_ns)
        );
    }
    Ok(bars)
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
        return bhavcopy::pull(vault, source, symbol, from, to, format).await;
    }
    let Some(symbol) = symbol else {
        bail_invalid!("name a symbol, or a whole market with `--market`");
    };
    let id: InstrumentId = symbols::resolve(symbol)
        .parse()
        .with_context(|| format!("invalid symbol `{symbol}`"))?;
    bhavcopy::refuse_raw(&id)?;
    let kind = bar_kind(resolution)?;
    let (from, to) = date_range(from, to)?;
    let end = to.unwrap_or_else(now_ns);
    let start = start_of(vault, &id, kind, from, end)?;
    let router = KeylessRouter::new()?;
    let synced = sync(&router, vault, &id, kind, start, end.min(now_ns())).await;
    clear_progress();
    let synced = synced?;

    let bars = vault.read_bars(&id, kind, start, end)?;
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
        eprintln!("note: the venue has no finished {resolution} bars for {id} in that range");
    }
    let segments: Vec<_> = vault
        .list_segments(Some(&id))?
        .into_iter()
        .filter(|s| s.kind == kind)
        .collect();
    runtime::emit_segments(format, &segments, &summary)
}

#[cfg(test)]
#[path = "history_tests.rs"]
mod tests;
