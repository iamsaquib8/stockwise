//! `stockwise statusbar`: each symbol's price and change on one line for tmux,
//! waybar, sketchybar and starship.
//!
//! Status bars run this every few seconds, so it answers from a small cache and
//! goes to the network at most once per [`FRESH_SECS`]. A failed fetch never
//! replaces a good cached quote; the old quote is shown marked stale.

use super::broker;
use super::config::WorkspaceConfig;
use super::portfolio::{self, Report, signed};
use super::quotes::{prices_note, source_failed, utc_time};
use crate::cli::error::bail_invalid;
use crate::cli::{OutputFormat, csv_escape};
use anyhow::{Context, Result};
use chrono::{DateTime, Local, TimeZone};
use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use stockwise_types::{Currency, InstrumentId, Price, QuoteUnit, Tick, fmt_age, private_fs};
use stockwise_venues::{BrokerQuotes, MarketFeed, Quoted, VenueError, route_venue};

const NS_PER_SEC: i64 = 1_000_000_000;
const FRESH_SECS: i64 = 5;
const FETCH_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_SYMBOLS: usize = 6;

/// Output dialect of `statusbar --format`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum StatusbarFormat {
    /// `#[fg=green]` colour codes for tmux's `status-right`
    Tmux,
    /// `{"text","tooltip","class"}` for a waybar custom module
    Waybar,
    /// `label='…' label.color=0xAARRGGBB`, to `eval` into `sketchybar --set`
    Sketchybar,
    /// Plain text for a starship `custom` module
    Starship,
}

/// One symbol's last good quote; `last` is `None` if it never had one.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Row {
    /// Canonical instrument id (`AUTO:AAPL`).
    pub id: String,
    /// Label on the line.
    pub symbol: String,
    pub venue: String,
    pub last: Option<Decimal>,
    pub bid: Option<Decimal>,
    pub ask: Option<Decimal>,
    pub size: Option<Decimal>,
    pub ts_ns: Option<i64>,
    /// Previous close, or the price 24 hours ago on crypto venues.
    pub prev: Option<Decimal>,
    /// Unix seconds of the fetch that produced the quote.
    pub fetched_at: i64,
    pub stale: bool,
    /// The venue has no such instrument.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub not_found: bool,
    /// What the feed quotes the listing in. The prices here are in its main currency all the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<QuoteUnit>,
    /// Why the price is not from the source that the user chose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_note: Option<String>,
}

impl Row {
    /// The instrument, with its unit when the feed has named one.
    pub(super) fn instrument(&self) -> Option<InstrumentId> {
        let id: InstrumentId = self.id.parse().ok()?;
        Some(match self.unit {
            Some(unit) => id.with_unit(unit),
            None => id,
        })
    }

    /// A current quote, asked for as `id`.
    pub(super) fn quoted(id: &InstrumentId, tick: &Tick, prev: Option<Price>, now: i64) -> Self {
        Self {
            id: id.to_string(),
            symbol: id.symbol().to_string(),
            venue: route_venue(id).to_string(),
            last: Some(tick.last.as_decimal()),
            bid: tick.bid.map(|p| p.as_decimal()),
            ask: tick.ask.map(|p| p.as_decimal()),
            size: Some(tick.size.as_decimal()),
            ts_ns: Some(tick.ts_ns),
            prev: prev.map(|p| p.as_decimal()),
            fetched_at: now,
            stale: false,
            not_found: false,
            unit: tick.instrument.unit(),
            source_note: None,
        }
    }

    /// [`Self::quoted`] with the source that answered.
    pub(super) fn shown(id: &InstrumentId, quoted: &Quoted, now: i64) -> Self {
        Self {
            venue: quoted.source.clone(),
            source_note: quoted.note.clone(),
            ..Self::quoted(id, &quoted.tick, quoted.prev, now)
        }
    }

    /// Seconds since the market made the price.
    pub(super) fn age_secs(&self, now: i64) -> Option<i64> {
        self.last?;
        let made = self.ts_ns.map_or(self.fetched_at, |ns| ns / NS_PER_SEC);
        Some((now - made).max(0))
    }

    fn is_24h(&self) -> bool {
        matches!(self.venue.as_str(), "binance" | "coinbase")
    }

    /// Percent change to two decimals; `None` when either price is unknown.
    fn change_pct(&self) -> Option<Decimal> {
        change_pct(self.last?, self.prev?)
    }
}

pub(super) fn change_pct(last: Decimal, prev: Decimal) -> Option<Decimal> {
    let pct = (last - prev)
        .checked_div(prev)?
        .checked_mul(Decimal::ONE_HUNDRED)?;
    Some(pct.round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero))
}

#[derive(Serialize, Deserialize, Default, Debug)]
struct Cache {
    attempted_at: i64,
    rows: Vec<Row>,
}

pub(super) fn cache_path(ids: &[InstrumentId]) -> PathBuf {
    let name = cache_name(ids);
    // A test must not write to the cache of the person who runs it.
    #[cfg(test)]
    return super::account::shared("cache").join(name);
    #[cfg(not(test))]
    stockwise_types::folders::cache_dir()
        .map(|d| d.join(&name))
        .unwrap_or_else(|| PathBuf::from(format!(".stockwise-{name}")))
}

fn cache_name(ids: &[InstrumentId]) -> String {
    // Order matters: it is the order on the line.
    let key: Vec<String> = ids.iter().map(ToString::to_string).collect();
    // FNV-1a 64-bit hash keeps cache paths short, safe, and keyed by the exact symbol list.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in key.join(",").bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("statusbar-{hash:016x}.json")
}

/// Keep `row`, a current quote, for when its source fails. The file is the one of a status bar with
/// only this symbol; `path` is any other in the same folder.
fn keep(path: &Path, id: &InstrumentId, row: &Row) {
    let cache = Cache {
        attempted_at: row.fetched_at,
        rows: vec![row.clone()],
    };
    write_cache(
        &path.with_file_name(cache_name(std::slice::from_ref(id))),
        &cache,
    );
}

/// The last good quote of `id` from [`keep`], however old. Only for showing: an order, `run` and the
/// risk checks need a price the market makes now.
fn kept(path: &Path, id: &InstrumentId) -> Option<Row> {
    let rows = saved(&path.with_file_name(cache_name(std::slice::from_ref(id))));
    rows.into_iter().find(|r| r.last.is_some())
}

/// [`keep`] a quote that a command has just shown.
pub(super) fn keep_quote(id: &InstrumentId, tick: &Tick, prev: Option<Price>, now: i64) {
    keep_row(id, &Row::quoted(id, tick, prev, now));
}

/// [`keep`] a row that a command has just shown.
pub(super) fn keep_row(id: &InstrumentId, row: &Row) {
    keep(&cache_path(std::slice::from_ref(id)), id, row);
}

/// The last good quote of `id` that any command has shown. See [`kept`].
pub(super) fn last_good(id: &InstrumentId) -> Option<Row> {
    kept(&cache_path(std::slice::from_ref(id)), id)
}

fn read_cache(path: &Path) -> Option<Cache> {
    let mut cache: Cache = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    // Saved by a version that did not say so when prices were in pence.
    let unclear = |row: &Row| {
        let id = row.instrument();
        row.last.is_some() && id.is_some_and(|id| id.currency_from_feed() && id.unit().is_none())
    };
    if cache.rows.iter().any(unclear) {
        cache.attempted_at = 0;
        cache.rows.retain(|row| !unclear(row));
    }
    Some(cache)
}

/// Best effort: a bar must still print when the cache cannot be written.
fn write_cache(path: &Path, cache: &Cache) {
    let Ok(body) = serde_json::to_vec(cache) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = private_fs::create_dir_all(parent);
    }
    // Several panes may run at once: never leave a half-written file behind.
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    if private_fs::write(&tmp, &body).is_ok() && std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

fn is_fresh(cache: &Cache, now: i64) -> bool {
    (0..FRESH_SECS).contains(&(now - cache.attempted_at))
}

/// The quotes of `ids`, all asked for at once.
pub(super) async fn fetch_all<F>(
    feed: &Arc<F>,
    ids: &[InstrumentId],
) -> Vec<Result<Quoted, VenueError>>
where
    F: MarketFeed + 'static,
{
    // The broker gets its requests one after the other, and when it fails a free source is still asked.
    let broker = feed.broker().map(|_| BrokerQuotes::extra_time(ids.len()));
    let base_limit = FETCH_TIMEOUT + broker.unwrap_or_default();
    let tasks: Vec<_> = ids
        .iter()
        .map(|id| {
            let (feed, id) = (Arc::clone(feed), id.clone());
            #[cfg(feature = "personal")]
            let limit = if id.is_amfi_fund()
                && stockwise_venues::feeds::amfi::cache_path().is_none_or(|p| !p.exists())
            {
                base_limit.max(Duration::from_secs(20))
            } else {
                base_limit
            };
            #[cfg(not(feature = "personal"))]
            let limit = base_limit;
            tokio::spawn(async move {
                tokio::time::timeout(limit, feed.fetch_quote_and_source(&id))
                    .await
                    .unwrap_or_else(|_| Err(VenueError::Timeout(format!("quote for {id}"))))
            })
        })
        .collect();
    let mut quotes = Vec::with_capacity(tasks.len());
    for task in tasks {
        let failed = |e| Err(VenueError::Http(format!("quote task failed: {e}")));
        quotes.push(task.await.unwrap_or_else(failed));
    }
    quotes
}

/// Why prices are not from the source that the user chose, each reason once.
pub(super) fn source_notes(rows: &[Row]) -> Vec<&str> {
    let mut notes: Vec<&str> = rows
        .iter()
        .filter_map(|r| r.source_note.as_deref())
        .collect();
    notes.sort_unstable();
    notes.dedup();
    notes
}

/// Fetch every symbol at once. Failed symbols keep their cached quote, marked
/// stale. Errors only when there is no quote at all to show.
async fn refresh<F>(
    feed: Arc<F>,
    ids: &[InstrumentId],
    path: &Path,
    now: i64,
) -> Result<(Vec<Row>, Vec<String>)>
where
    F: MarketFeed + 'static,
{
    let quotes = fetch_all(&feed, ids).await;
    // Read after fetching, so quotes another pane saved meanwhile are not overwritten.
    let old = read_cache(path).unwrap_or_default().rows;
    let mut rows = Vec::with_capacity(ids.len());
    let mut errors = Vec::new();
    let mut first_error = None;
    for (id, quote) in ids.iter().zip(quotes) {
        let key = id.to_string();
        rows.push(match quote {
            Ok(quoted) => {
                let row = Row::shown(id, &quoted, now);
                keep(path, id, &row);
                row
            }
            Err(err) => {
                let not_found = matches!(err, VenueError::NotFound(_));
                // Else what any command saved of this symbol says nothing any more.
                let failed = source_failed(&err);
                let others = failed.then(|| kept(path, id)).flatten();
                let shared =
                    path.file_name() == Some(cache_name(std::slice::from_ref(id)).as_ref());
                errors.push(format!("{id}: {err}"));
                first_error.get_or_insert(err);
                let old = old.iter().find(|r| r.id == key && r.last.is_some());
                let old = old.filter(|_| failed || !shared);
                let newest = old.cloned().into_iter().chain(others);
                match newest.max_by_key(|r| r.fetched_at) {
                    Some(row) => Row {
                        stale: true,
                        not_found,
                        ..row
                    },
                    None => Row {
                        id: key,
                        symbol: id.symbol().to_string(),
                        venue: route_venue(id).to_string(),
                        not_found,
                        ..Row::default()
                    },
                }
            }
        });
    }
    if let Some(err) = first_error
        && rows.iter().all(|r| r.last.is_none())
    {
        return Err(err).with_context(|| format!("all quotes failed: {}", errors.join("; ")));
    }
    write_cache(
        path,
        &Cache {
            attempted_at: now,
            rows: rows.clone(),
        },
    );
    Ok((rows, errors))
}

/// The cached rows while they are fresh, without building a feed; else a [`refresh`].
/// Symbols that failed are named on stderr.
pub(super) async fn load<F>(
    feed: impl FnOnce() -> Result<F>,
    ids: &[InstrumentId],
    path: &Path,
    now: i64,
) -> Result<Vec<Row>>
where
    F: MarketFeed + 'static,
{
    let (rows, errors) = load_quietly(feed, ids, path, now).await?;
    for error in &errors {
        eprintln!("warning: {error}");
    }
    for note in source_notes(&rows) {
        eprintln!("warning: {note}");
    }
    Ok(rows)
}

/// [`load`] for a caller that shows failures itself.
pub(super) async fn load_quietly<F>(
    feed: impl FnOnce() -> Result<F>,
    ids: &[InstrumentId],
    path: &Path,
    now: i64,
) -> Result<(Vec<Row>, Vec<String>)>
where
    F: MarketFeed + 'static,
{
    match read_cache(path).filter(|c| is_fresh(c, now)) {
        Some(cache) => Ok((cache.rows, Vec::new())),
        None => refresh(Arc::new(feed()?), ids, path, now).await,
    }
}

/// Quotes of now, without the saved ones and without saving them. Also whether all of them came.
pub(super) async fn load_now(
    feed: impl MarketFeed + 'static,
    ids: &[InstrumentId],
    now: i64,
) -> (Vec<Row>, bool) {
    let quotes = fetch_all(&Arc::new(feed), ids).await;
    let whole = quotes.iter().all(Result::is_ok);
    let rows = ids.iter().zip(quotes);
    let rows = rows.filter_map(|(id, quote)| Some(Row::shown(id, &quote.ok()?, now)));
    (rows.collect(), whole)
}

/// The last saved rows, however old.
pub(super) fn saved(path: &Path) -> Vec<Row> {
    read_cache(path).unwrap_or_default().rows
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Direction {
    Up,
    Down,
    Flat,
    Unknown,
}

impl Direction {
    fn of(pct: Option<Decimal>) -> Self {
        match pct {
            Some(p) if p > Decimal::ZERO => Self::Up,
            Some(p) if p < Decimal::ZERO => Self::Down,
            Some(_) => Self::Flat,
            None => Self::Unknown,
        }
    }
}

fn signed_pct(p: Decimal) -> String {
    let sign = if p.is_sign_negative() && !p.is_zero() {
        "-"
    } else {
        "+"
    };
    format!("{sign}{:.2}%", p.abs())
}

/// Symbols come from the command line and config files.
fn clean(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

/// The change, with `24h` where it is not measured from a previous close.
fn change_text(row: &Row) -> Option<String> {
    let pct = signed_pct(row.change_pct()?);
    Some(if row.is_24h() {
        format!("{pct} 24h")
    } else {
        pct
    })
}

fn price_text(row: &Row) -> String {
    row.last
        .map_or_else(|| "n/a".into(), |p| p.normalize().to_string())
}

/// `(stale, 3h old)`, from the oldest price that could not be refreshed.
fn stale_note(rows: &[Row], now: i64) -> Option<String> {
    let stale = rows.iter().filter(|r| r.stale);
    let oldest = stale.filter_map(|r| r.age_secs(now)).max()?;
    let age = fmt_age(oldest.saturating_mul(NS_PER_SEC));
    Some(format!("(stale, {age} old)"))
}

/// The line, with `symbol` escaping the label and `paint` colouring the change.
fn line(
    rows: &[Row],
    pct_only: bool,
    symbol: impl Fn(&str) -> String,
    paint: impl Fn(Direction, String) -> String,
) -> String {
    rows.iter()
        .map(|row| {
            let mut parts = vec![symbol(&clean(&row.symbol))];
            if !pct_only {
                parts.push(price_text(row));
            }
            match change_text(row) {
                Some(text) => parts.push(paint(Direction::of(row.change_pct()), text)),
                None if pct_only => parts.push("—".into()),
                None => {}
            }
            parts.join(" ")
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Where the prices on the line are from and when they were made.
fn source_note<Tz: TimeZone>(rows: &[Row], tz: &Tz) -> Option<String>
where
    Tz::Offset: std::fmt::Display,
{
    let priced = rows.iter().filter(|r| r.last.is_some());
    prices_note(
        priced.filter_map(|r| Some((r.venue.as_str(), r.ts_ns?))),
        tz,
    )
}

fn plain_line(rows: &[Row], pct_only: bool, now: i64) -> String {
    let mut out = line(rows, pct_only, str::to_string, |_, t| t);
    if let Some(note) = stale_note(rows, now) {
        out = format!("{out} {note}");
    }
    out
}

/// Waybar parses Pango markup unless the module sets `escape`.
fn pango_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Quote a value for `sh`: single quotes, with `'` written as `'\''`.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn tooltip<Tz: TimeZone>(rows: &[Row], pct_only: bool, tz: &Tz, now: i64) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let mut lines: Vec<String> = rows
        .iter()
        .map(|row| {
            let mut text = clean(&row.symbol);
            if !pct_only {
                text = format!("{text} {}", price_text(row));
            }
            let since = if row.is_24h() {
                "over 24 hours"
            } else {
                "since previous close"
            };
            match row.change_pct() {
                Some(p) => format!("{text} {} {since}", signed_pct(p)),
                None => format!("{text} change unknown"),
            }
        })
        .collect();
    lines.extend(source_note(rows, tz));
    lines.extend(stale_note(rows, now));
    lines.join("\n")
}

/// Render `rows` for a status bar. Pure: everything comes from the arguments.
fn render<Tz: TimeZone>(
    rows: &[Row],
    format: Option<StatusbarFormat>,
    pct_only: bool,
    tz: &Tz,
    now: i64,
) -> String
where
    Tz::Offset: std::fmt::Display,
{
    // A bar has one colour and class: the first symbol's.
    let first = Direction::of(rows.first().and_then(Row::change_pct));
    let stale = rows.iter().any(|r| r.stale);
    match format {
        // A bar has little room, so only the plain text and waybar's tooltip name the source.
        None => {
            let mut out = line(rows, pct_only, str::to_string, |_, t| t);
            if let Some(note) = source_note(rows, tz) {
                out = format!("{out} ({note})");
            }
            if let Some(note) = stale_note(rows, now) {
                out = format!("{out} {note}");
            }
            out
        }
        Some(StatusbarFormat::Starship) => plain_line(rows, pct_only, now),
        Some(StatusbarFormat::Tmux) => {
            // tmux reads `#` as the start of a format; a literal one is `##`.
            let mut out = line(
                rows,
                pct_only,
                |s| s.replace('#', "##"),
                |dir, text| match dir {
                    Direction::Up => format!("#[fg=green]{text}#[default]"),
                    Direction::Down => format!("#[fg=red]{text}#[default]"),
                    _ => text,
                },
            );
            if let Some(note) = stale_note(rows, now) {
                out = format!("{out} #[fg=yellow]{note}#[default]");
            }
            out
        }
        Some(StatusbarFormat::Waybar) => {
            let class = match first {
                _ if stale => "stale",
                Direction::Up => "up",
                Direction::Down => "down",
                Direction::Flat => "flat",
                Direction::Unknown => "unknown",
            };
            serde_json::json!({
                "text": pango_escape(&plain_line(rows, pct_only, now)),
                "tooltip": pango_escape(&tooltip(rows, pct_only, tz, now)),
                "class": class,
            })
            .to_string()
        }
        Some(StatusbarFormat::Sketchybar) => {
            let color = match first {
                _ if stale => "0xffd29922",
                Direction::Up => "0xff3fb950",
                Direction::Down => "0xfff85149",
                Direction::Flat | Direction::Unknown => "0xffc9d1d9",
            };
            format!(
                "label={} label.color={color}",
                sh_quote(&plain_line(rows, pct_only, now))
            )
        }
    }
}

/// The `--json` row. `--pct-only` leaves every price field out.
fn json_row(row: &Row, pct_only: bool, now: i64) -> serde_json::Value {
    let mut out = serde_json::json!({
        "symbol": row.id,
        "venue": row.venue,
        "change_pct": row.change_pct(),
        "change_basis": if row.is_24h() { "24h" } else { "previous_close" },
        "stale": row.stale,
        "source": row.venue,
        "time": row.ts_ns.map(utc_time),
        "age_seconds": row.age_secs(now),
    });
    if let Some(note) = &row.source_note {
        out["source_note"] = note.as_str().into();
    }
    if !pct_only {
        let spread = row.bid.zip(row.ask).map(|(b, a)| a - b);
        let text = |v: Option<Decimal>| v.map(|d| d.to_string());
        out["last"] = text(row.last).into();
        out["bid"] = text(row.bid).into();
        out["ask"] = text(row.ask).into();
        out["spread"] = text(spread).into();
        out["size"] = text(row.size).into();
        out["ts_ns"] = row.ts_ns.into();
        out["prev_close"] = text(row.prev).into();
    }
    out
}

fn csv(rows: &[Row], pct_only: bool, now: i64) -> String {
    let mut out = String::from(
        "symbol,venue,last,bid,ask,spread,size,ts_ns,prev_close,change_pct,change_basis,stale,source,time,age_seconds",
    );
    for row in rows {
        let v = json_row(row, pct_only, now);
        let cells: Vec<String> = out
            .lines()
            .next()
            .unwrap_or_default()
            .split(',')
            .map(|key| match &v[key] {
                serde_json::Value::Null => String::new(),
                serde_json::Value::String(s) => csv_escape(s),
                other => csv_escape(&other.to_string()),
            })
            .collect();
        out.push('\n');
        out.push_str(&cells.join(","));
    }
    out
}

/// The symbols on the line: each once, in order, although two groups may list it.
fn line_ids(mut ids: Vec<InstrumentId>) -> Vec<InstrumentId> {
    let mut seen = std::collections::HashSet::new();
    ids.retain(|id| seen.insert(id.clone()));
    ids.truncate(MAX_SYMBOLS);
    ids
}

/// Execute `stockwise statusbar`.
pub async fn run_statusbar(
    cfg: &WorkspaceConfig,
    symbols: &[String],
    format: Option<StatusbarFormat>,
    pct_only: bool,
    output: OutputFormat,
) -> Result<()> {
    if format.is_some() && output != OutputFormat::Human {
        bail_invalid!("`--format` cannot be combined with `--json` or `--csv`");
    }
    let symbols = super::runtime::default_symbols_or_fallback(symbols);
    let ids = line_ids(super::runtime::parse_ids(&symbols)?);
    let path = cache_path(&ids);
    let now = chrono::Utc::now().timestamp();
    let rows = load(|| broker::router(cfg), &ids, &path, now).await?;
    match output {
        OutputFormat::Human => println!("{}", render(&rows, format, pct_only, &Local, now)),
        OutputFormat::Json => {
            let out: Vec<_> = rows.iter().map(|r| json_row(r, pct_only, now)).collect();
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        OutputFormat::Csv => println!("{}", csv(&rows, pct_only, now)),
    }
    Ok(())
}

/// `$48.2k`, `₹12.4L`: one decimal, with lakh and crore for rupees.
fn short_money(amount: Decimal, currency: Currency) -> String {
    // Largest first. A unit starts where the one below would round up into it.
    let units: [(i64, &str); 3] = if currency == Currency::INR {
        [(10_000_000, "Cr"), (100_000, "L"), (1_000, "k")]
    } else {
        [(1_000_000_000, "B"), (1_000_000, "M"), (1_000, "k")]
    };
    let abs = amount.abs();
    let round = |v: Decimal, places| {
        v.round_dp_with_strategy(places, RoundingStrategy::MidpointAwayFromZero)
    };
    let unit = units.iter().enumerate().find(|(i, (size, _))| {
        let below = units.get(i + 1).map_or(10, |u| u.0);
        abs >= Decimal::from(*size) - Decimal::from(below) / Decimal::from(20)
    });
    let body = match unit {
        Some((_, (size, suffix))) => {
            format!("{:.1}{suffix}", round(abs / Decimal::from(*size), 1))
        }
        None => round(abs, 0).to_string(),
    };
    let sign = if amount.is_sign_negative() && body != "0" {
        "-"
    } else {
        ""
    };
    let symbol = match currency.code() {
        "USD" => "$".into(),
        "INR" => "₹".into(),
        "EUR" => "€".into(),
        "GBP" => "£".into(),
        code => format!("{code} "),
    };
    format!("{sign}{symbol}{body}")
}

/// The portfolio on one line, in the dialect of `format`.
fn render_portfolio<Tz: TimeZone>(
    report: &Report,
    format: Option<StatusbarFormat>,
    pct_only: bool,
    tz: &Tz,
) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let total = report.total.as_ref();
    let pct = total.and_then(portfolio::Sum::day_pct);
    let pct_text = pct.map(|p| format!("{}%", signed(p, 1)));
    let amount = total
        .filter(|_| !pct_only)
        .map(|t| short_money(t.value, t.currency));
    let dir = Direction::of(
        pct.map(|p| p.round_dp_with_strategy(1, RoundingStrategy::MidpointAwayFromZero)),
    );
    let stale_note = report
        .stale_since
        .and_then(|t| DateTime::from_timestamp(t, 0))
        .map(|t| {
            format!(
                "(stale, as of {})",
                t.with_timezone(tz).format("%d %b %H:%M")
            )
        });
    let count = |no_prev: bool| {
        let mut names: Vec<&str> = report
            .left_out
            .iter()
            .filter(|(_, why)| (*why == portfolio::NO_PREV) == no_prev)
            .map(|(s, _)| s.as_str())
            .collect();
        names.sort_unstable();
        names.dedup();
        names.len()
    };
    let (missing, no_prev) = (count(false), count(true));
    let notes: Vec<String> = [(missing, "left out"), (no_prev, "not in today's change")]
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, what)| format!("({n} {what})"))
        .collect();
    let line = |paint: &dyn Fn(String) -> String| {
        let mut parts: Vec<String> = amount.iter().cloned().collect();
        parts.extend(pct_text.clone().map(paint));
        if parts.is_empty() {
            parts.push(if report.holdings.is_empty() {
                "no positions".into()
            } else {
                "portfolio n/a".into()
            });
        }
        parts.extend(notes.clone());
        parts.join(" ")
    };
    let mut plain = line(&|t| t);
    if let Some(note) = &stale_note {
        plain = format!("{plain} {note}");
    }
    let stale = stale_note.is_some() || missing > 0;
    match format {
        None => {
            let mut out = line(&|t| t);
            if let Some(note) = report.prices_note(tz) {
                out = format!("{out} ({note})");
            }
            if let Some(note) = &stale_note {
                out = format!("{out} {note}");
            }
            out
        }
        Some(StatusbarFormat::Starship) => plain,
        Some(StatusbarFormat::Tmux) => {
            let mut out = line(&|t| match dir {
                Direction::Up => format!("#[fg=green]{t}#[default]"),
                Direction::Down => format!("#[fg=red]{t}#[default]"),
                _ => t,
            });
            if let Some(note) = &stale_note {
                out = format!("{out} #[fg=yellow]{note}#[default]");
            }
            out
        }
        Some(StatusbarFormat::Waybar) => {
            let class = match dir {
                _ if stale => "stale",
                Direction::Up => "up",
                Direction::Down => "down",
                Direction::Flat => "flat",
                Direction::Unknown => "unknown",
            };
            let mut lines = vec![match total.and_then(|t| Some((t, t.day?))) {
                Some((t, day)) if !pct_only => format!(
                    "{} {} {} since previous close",
                    t.currency.code(),
                    signed(day, 2),
                    pct_text.clone().unwrap_or_default()
                ),
                _ => format!(
                    "{} since previous close",
                    pct_text.as_deref().unwrap_or("change unknown")
                ),
            }];
            lines.extend(
                report
                    .left_out
                    .iter()
                    .map(|(s, why)| portfolio::left_out_line(s, why)),
            );
            lines.extend(report.prices_note(tz));
            lines.extend(stale_note.clone());
            serde_json::json!({
                "text": pango_escape(&plain),
                "tooltip": pango_escape(&lines.join("\n")),
                "class": class,
            })
            .to_string()
        }
        Some(StatusbarFormat::Sketchybar) => {
            let color = match dir {
                _ if stale => "0xffd29922",
                Direction::Up => "0xff3fb950",
                Direction::Down => "0xfff85149",
                Direction::Flat | Direction::Unknown => "0xffc9d1d9",
            };
            format!("label={} label.color={color}", sh_quote(&plain))
        }
    }
}

/// The `--json` object of `--portfolio`. `--pct-only` leaves every amount out.
fn portfolio_json(report: &Report, base: Currency, pct_only: bool) -> serde_json::Value {
    let sum = report.total.as_ref().map(portfolio::sum_json);
    let field = |key: &str| {
        sum.as_ref()
            .map_or(serde_json::Value::Null, |s| s[key].clone())
    };
    let mut out = serde_json::json!({
        "currency": base.code(),
        "day_change_pct": field("day_change_pct"),
        "stale": report.stale_since.is_some(),
        "left_out": portfolio::left_out_json(report),
        "source": report.sources().join(","),
        "time": report.oldest_price().map(utc_time),
    });
    if !pct_only {
        for key in ["value", "day_change", "total_gain"] {
            out[key] = field(key);
        }
    }
    out
}

fn portfolio_csv(report: &Report, base: Currency, pct_only: bool) -> String {
    let v = portfolio_json(report, base, pct_only);
    let keys = [
        "currency",
        "value",
        "day_change",
        "day_change_pct",
        "total_gain",
        "stale",
        "left_out",
        "source",
        "time",
    ];
    let cells: Vec<String> = keys
        .iter()
        .map(|key| match &v[*key] {
            serde_json::Value::Null => String::new(),
            serde_json::Value::String(s) => csv_escape(s),
            serde_json::Value::Array(a) => csv_escape(
                &a.iter()
                    .filter_map(|item| item["symbol"].as_str())
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            other => csv_escape(&other.to_string()),
        })
        .collect();
    format!("{}\n{}", keys.join(","), cells.join(","))
}

/// Execute `stockwise statusbar --portfolio`.
pub async fn run_portfolio(
    cfg: &WorkspaceConfig,
    paper: bool,
    format: Option<StatusbarFormat>,
    pct_only: bool,
    output: OutputFormat,
) -> Result<()> {
    if format.is_some() && output != OutputFormat::Human {
        bail_invalid!("`--format` cannot be combined with `--json` or `--csv`");
    }
    let (report, ..) = portfolio::load_report(cfg, paper).await?;
    match output {
        OutputFormat::Human => {
            println!("{}", render_portfolio(&report, format, pct_only, &Local));
        }
        OutputFormat::Json => println!(
            "{}",
            serde_json::to_string_pretty(&portfolio_json(&report, cfg.currency, pct_only))?
        ),
        OutputFormat::Csv => println!("{}", portfolio_csv(&report, cfg.currency, pct_only)),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use chrono::Utc;
    use rust_decimal_macros::dec;
    use std::sync::atomic::{AtomicBool, Ordering};
    use stockwise_types::{Bar, Price, Qty, SessionState, Tick};

    const NOW: i64 = 1_700_000_000;

    #[derive(Default)]
    struct FakeFeed {
        down: AtomicBool,
    }

    #[async_trait]
    impl MarketFeed for FakeFeed {
        fn id(&self) -> &str {
            "fake"
        }

        async fn fetch_quote(&self, instrument: &InstrumentId) -> Result<Tick, VenueError> {
            // `BAD` always fails; everything fails while `down`; `GONE` does not exist.
            if instrument.symbol() == "GONE" && !self.down.load(Ordering::SeqCst) {
                return Err(VenueError::NotFound("GONE".into()));
            }
            if self.down.load(Ordering::SeqCst) || instrument.symbol() == "BAD" {
                return Err(VenueError::Disconnected("offline".into()));
            }
            Ok(Tick {
                instrument: instrument.clone(),
                ts_ns: NOW * NS_PER_SEC,
                last: Price::try_new(dec!(101)).unwrap(),
                size: Qty::new(dec!(1)),
                bid: None,
                ask: None,
                session: SessionState::Regular,
            })
        }

        async fn fetch_bars(
            &self,
            _: &InstrumentId,
            _: &str,
            _: usize,
        ) -> Result<Vec<Bar>, VenueError> {
            Ok(Vec::new())
        }
    }

    fn ids(symbols: &[&str]) -> Vec<InstrumentId> {
        symbols.iter().map(|s| s.parse().unwrap()).collect()
    }

    /// A cache file in a folder of its own, because kept quotes lie beside it.
    fn temp_path(name: &str) -> PathBuf {
        let name = format!("stockwise-statusbar-{}-{name}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        folder.join("bar.json")
    }

    fn row(symbol: &str, venue: &str, last: Decimal, prev: Option<Decimal>) -> Row {
        Row {
            id: format!("AUTO:{symbol}"),
            symbol: symbol.into(),
            venue: venue.into(),
            last: Some(last),
            prev,
            ts_ns: Some(NOW * NS_PER_SEC),
            fetched_at: NOW,
            ..Row::default()
        }
    }

    fn sample() -> Vec<Row> {
        vec![
            row("AAPL", "yahoo", dec!(101), Some(dec!(100))),
            row("BTC-USD", "coinbase", dec!(99), Some(dec!(100))),
            row("FLAT", "yahoo", dec!(100.001), Some(dec!(100))),
            row("NEW", "yahoo", dec!(5.50), None),
        ]
    }

    fn show(rows: &[Row], format: Option<StatusbarFormat>, pct_only: bool) -> String {
        render(rows, format, pct_only, &Utc, NOW)
    }

    #[test]
    fn a_saved_price_that_may_be_in_pence_is_not_used() {
        let path = temp_path("pence");
        let old = r#"{"attempted_at":1700000000,"rows":[
            {"id":"AUTO:VOD.L","symbol":"VOD.L","venue":"yahoo","last":"126.7","bid":null,"ask":null,"size":null,"ts_ns":1,"prev":"120","fetched_at":1700000000,"stale":false},
            {"id":"AUTO:AAPL","symbol":"AAPL","venue":"yahoo","last":"200","bid":null,"ask":null,"size":null,"ts_ns":1,"prev":"198","fetched_at":1700000000,"stale":false}]}"#;
        std::fs::write(&path, old).unwrap();
        let cache = read_cache(&path).unwrap();
        assert_eq!(cache.rows.len(), 1, "AAPL only");
        assert!(!is_fresh(&cache, 1_700_000_001), "asked for again");
        let row = Row {
            unit: Some(QuoteUnit::from_feed("GBp").unwrap()),
            ..row("VOD.L", "yahoo", dec!(1.267), None)
        };
        let rows = vec![row];
        let cache = Cache {
            attempted_at: NOW,
            rows: rows.clone(),
        };
        write_cache(&path, &cache);
        assert_eq!(read_cache(&path).unwrap().rows, rows);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn up_down_flat_and_unknown_in_every_format() {
        let rows = sample();
        let plain = "AAPL 101 +1.00% | BTC-USD 99 -1.00% 24h | FLAT 100.001 +0.00% | NEW 5.5";
        assert_eq!(
            show(&rows, None, false),
            format!("{plain} (Yahoo Finance and Coinbase, 14 Nov 22:13)")
        );
        assert_eq!(show(&rows, Some(StatusbarFormat::Starship), false), plain);
        assert_eq!(
            show(&rows, Some(StatusbarFormat::Tmux), false),
            "AAPL 101 #[fg=green]+1.00%#[default] | BTC-USD 99 #[fg=red]-1.00% 24h#[default] \
             | FLAT 100.001 +0.00% | NEW 5.5"
        );
        assert_eq!(
            show(&rows, Some(StatusbarFormat::Sketchybar), false),
            format!("label='{plain}' label.color=0xff3fb950")
        );
        let waybar: serde_json::Value =
            serde_json::from_str(&show(&rows, Some(StatusbarFormat::Waybar), false)).unwrap();
        assert_eq!(waybar["text"], plain);
        assert_eq!(waybar["class"], "up");
        assert_eq!(
            waybar["tooltip"],
            "AAPL 101 +1.00% since previous close\nBTC-USD 99 -1.00% over 24 hours\n\
             FLAT 100.001 +0.00% since previous close\nNEW 5.5 change unknown\n\
             Yahoo Finance and Coinbase, 14 Nov 22:13"
        );
        for (i, class) in [(1, "down"), (2, "flat"), (3, "unknown")] {
            let out = show(&rows[i..], Some(StatusbarFormat::Waybar), false);
            assert!(out.contains(&format!("\"class\":\"{class}\"")), "{out}");
        }
    }

    #[test]
    fn pct_only_shows_no_price_anywhere() {
        let rows = sample();
        assert_eq!(
            show(&rows, None, true),
            "AAPL +1.00% | BTC-USD -1.00% 24h | FLAT +0.00% | NEW — \
             (Yahoo Finance and Coinbase, 14 Nov 22:13)"
        );
        for out in [
            show(&rows, Some(StatusbarFormat::Waybar), true),
            serde_json::to_string(
                &rows
                    .iter()
                    .map(|r| json_row(r, true, NOW))
                    .collect::<Vec<_>>(),
            )
            .unwrap(),
            csv(&rows, true, NOW),
        ] {
            for price in ["101", "99", "100.001", "5.5"] {
                assert!(!out.contains(price), "{price} in {out}");
            }
        }
    }

    #[test]
    fn machine_output_says_the_source_and_the_time() {
        let rows = sample();
        for pct_only in [false, true] {
            let json = json_row(&rows[1], pct_only, NOW + 60);
            assert_eq!(json["source"], "coinbase");
            assert_eq!(json["time"], "2023-11-14T22:13:20Z");
            assert_eq!(json["age_seconds"], 60);
            let csv = csv(&rows, pct_only, NOW + 60);
            assert!(
                csv.lines()
                    .next()
                    .unwrap()
                    .ends_with(",source,time,age_seconds")
            );
            assert!(
                csv.lines()
                    .nth(1)
                    .unwrap()
                    .ends_with(",yahoo,2023-11-14T22:13:20Z,60"),
                "{csv}"
            );
        }
        let never = Row {
            last: None,
            ts_ns: None,
            ..rows[0].clone()
        };
        assert!(json_row(&never, false, NOW)["time"].is_null());
        assert_eq!(show(&[never], None, false), "AAPL n/a");
    }

    #[test]
    fn symbols_are_escaped_per_format() {
        let rows = vec![row("A#'&<\n", "yahoo", dec!(1), None)];
        assert!(show(&rows, Some(StatusbarFormat::Tmux), false).starts_with("A##'&< 1"));
        assert_eq!(
            show(&rows, Some(StatusbarFormat::Sketchybar), false),
            r"label='A#'\''&< 1' label.color=0xffc9d1d9"
        );
        let waybar: serde_json::Value =
            serde_json::from_str(&show(&rows, Some(StatusbarFormat::Waybar), false)).unwrap();
        assert_eq!(waybar["text"], "A#'&amp;&lt; 1");
    }

    #[tokio::test]
    async fn failures_keep_good_quotes_and_mark_them_stale() {
        let feed = Arc::new(FakeFeed::default());
        let path = temp_path("stale");
        let list = ids(&["AAPL", "BAD"]);

        let (rows, errors) = refresh(Arc::clone(&feed), &list, &path, NOW).await.unwrap();
        assert_eq!(
            show(&rows, Some(StatusbarFormat::Starship), false),
            "AAPL 101 | BAD n/a"
        );
        assert_eq!(errors.len(), 1);
        assert!(
            !rows[1].not_found,
            "a broken connection is not a missing symbol"
        );
        assert_eq!(saved(&path), rows);

        feed.down.store(true, Ordering::SeqCst);
        let (rows, _) = refresh(Arc::clone(&feed), &list, &path, NOW + 60)
            .await
            .unwrap();
        assert_eq!(
            render(&rows, None, false, &Utc, NOW + 60),
            "AAPL 101 | BAD n/a (Yahoo Finance, 14 Nov 22:13) (stale, 1m old)"
        );
        assert!(show(&rows, Some(StatusbarFormat::Waybar), false).contains("\"class\":\"stale\""));
        // A cache hit still says stale, and the good quote survives the failure.
        let cache = read_cache(&path).unwrap();
        assert!(is_fresh(&cache, NOW + 64));
        assert!(!is_fresh(&cache, NOW + 65));
        assert!(!is_fresh(&cache, NOW));
        assert_eq!(cache.rows, rows);
        assert_eq!(cache.rows[0].last, Some(dec!(101)));
        assert_eq!(cache.rows[0].fetched_at, NOW);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn a_price_from_another_list_of_symbols_is_the_last_good_one() {
        let path = temp_path("shared");
        let feed = Arc::new(FakeFeed::default());
        refresh(Arc::clone(&feed), &ids(&["AAPL", "MSFT"]), &path, NOW)
            .await
            .unwrap();
        feed.down.store(true, Ordering::SeqCst);
        let other = path.with_file_name("other.json");
        let (rows, _) = refresh(feed, &ids(&["AAPL"]), &other, NOW + 7200)
            .await
            .unwrap();
        assert!(rows[0].stale);
        assert_eq!(
            render(
                &rows,
                Some(StatusbarFormat::Starship),
                false,
                &Utc,
                NOW + 7200
            ),
            "AAPL 101 (stale, 2h old)"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The source answered that it has no such symbol, so a price that another command saved is no news.
    #[tokio::test]
    async fn a_symbol_that_does_not_exist_gets_no_price_from_another_command() {
        let path = temp_path("gone-saved");
        let list = ids(&["GONE"]);
        keep(&path, &list[0], &row("GONE", "yahoo", dec!(50), None));
        let feed = Arc::new(FakeFeed::default());
        let both = ids(&["AAPL", "GONE"]);
        let (rows, _) = refresh(Arc::clone(&feed), &both, &path, NOW).await.unwrap();
        assert!(rows[1].not_found && rows[1].last.is_none(), "{rows:?}");
        // A bar with only this symbol uses the same file as the other commands.
        let own = path.with_file_name(cache_name(&list));
        let err = refresh(Arc::clone(&feed), &list, &own, NOW).await;
        assert!(err.unwrap_err().to_string().contains("GONE"));
        // Without an answer the price still means something.
        feed.down.store(true, Ordering::SeqCst);
        let (rows, _) = refresh(feed, &list, &own, NOW).await.unwrap();
        assert!(rows[0].stale && rows[0].last == Some(dec!(50)), "{rows:?}");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_kept_quote_keeps_its_unit_and_one_without_is_dropped() {
        let path = temp_path("unit");
        let id: InstrumentId = "VOD.L".parse().unwrap();
        let mut pounds = row("VOD.L", "yahoo", dec!(1.267), None);
        pounds.unit = Some(QuoteUnit::from_feed("GBp").unwrap());
        keep(&path, &id, &pounds);
        assert_eq!(kept(&path, &id), Some(pounds.clone()));
        pounds.unit = None;
        keep(&path, &id, &pounds);
        assert_eq!(kept(&path, &id), None);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn a_symbol_that_does_not_exist_is_remembered_as_such() {
        let path = temp_path("gone");
        let feed = || Ok(FakeFeed::default());
        let (rows, _) = load_quietly(feed, &ids(&["AAPL", "GONE"]), &path, NOW)
            .await
            .unwrap();
        assert!(rows[1].not_found && !rows[0].not_found);
        assert!(saved(&path)[1].not_found);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn nothing_to_show_is_an_error_and_writes_no_cache() {
        let feed = Arc::new(FakeFeed::default());
        feed.down.store(true, Ordering::SeqCst);
        let path = temp_path("empty");
        let err = refresh(feed, &ids(&["AAPL", "MSFT"]), &path, NOW)
            .await
            .unwrap_err();
        assert!(crate::cli::error::json_error(&err).contains("\"code\":\"network\""));
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn a_fresh_cache_never_builds_a_feed() {
        let path = temp_path("fresh");
        let list = ids(&["AAPL"]);
        let first = load(|| Ok(FakeFeed::default()), &list, &path, NOW)
            .await
            .unwrap();
        let no_feed = || -> Result<FakeFeed> { panic!("went to the network") };
        let again = load(no_feed, &list, &path, NOW + 4).await.unwrap();
        assert_eq!(again, first);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn short_amounts_round_before_they_choose_a_unit() {
        use Currency as C;
        for (amount, currency, text) in [
            (dec!(48_249), C::USD, "$48.2k"),
            (dec!(999.4), C::USD, "$999"),
            (dec!(999_950), C::USD, "$1.0M"),
            (dec!(-1_200), C::USD, "-$1.2k"),
            (dec!(-0.4), C::USD, "$0"),
            (dec!(1_240_000), C::INR, "₹12.4L"),
            (dec!(99_999), C::INR, "₹1.0L"),
            (dec!(9_999_000), C::INR, "₹1.0Cr"),
        ] {
            assert_eq!(short_money(amount, currency), text, "{amount}");
        }
        assert_eq!(signed(dec!(-0.04), 1), "+0.0");
    }

    #[test]
    fn the_portfolio_line_in_every_format() {
        use crate::cli::portfolio::tests::{NOW as THEN, holdings};
        let (positions, rows) = holdings();
        let report = portfolio::report(&positions, &rows, Currency::USD, THEN);
        let show = |format, pct_only| render_portfolio(&report, format, pct_only, &Utc);
        assert_eq!(
            show(None, false),
            "$3.5k +0.4% (Yahoo Finance, 14 Nov 22:13)"
        );
        let json = portfolio_json(&report, Currency::USD, true);
        assert_eq!(json["source"], "yahoo");
        assert_eq!(json["time"], "2023-11-14T22:13:20Z");
        assert_eq!(show(Some(StatusbarFormat::Starship), true), "+0.4%");
        assert_eq!(
            show(Some(StatusbarFormat::Tmux), false),
            "$3.5k #[fg=green]+0.4%#[default]"
        );
        assert_eq!(
            show(Some(StatusbarFormat::Sketchybar), false),
            "label='$3.5k +0.4%' label.color=0xff3fb950"
        );
        for out in [
            show(Some(StatusbarFormat::Waybar), true),
            portfolio_json(&report, Currency::USD, true).to_string(),
            portfolio_csv(&report, Currency::USD, true),
        ] {
            for amount in ["3.5k", "3543", "13.75", "238", "2000", "1235"] {
                assert!(!out.contains(amount), "{amount} in {out}");
            }
        }
        let partial = portfolio::report(&positions, &rows[..2], Currency::USD, THEN);
        assert_eq!(
            render_portfolio(&partial, Some(StatusbarFormat::Starship), false, &Utc),
            "$2.0k +1.0% (1 left out)"
        );
        let mut rows = rows.clone();
        rows[0].prev = None;
        let no_prev = portfolio::report(&positions, &rows, Currency::USD, THEN);
        assert_eq!(
            render_portfolio(&no_prev, Some(StatusbarFormat::Starship), false, &Utc),
            "$3.5k -0.4% (1 not in today's change)"
        );
    }

    #[test]
    fn a_symbol_in_two_groups_is_on_the_line_once() {
        let listed = ids(&[
            "AAPL", "NVDA", "AAPL", "MSFT", "TCS.NS", "INFY.NS", "SPY", "QQQ",
        ]);
        let once = ids(&["AAPL", "NVDA", "MSFT", "TCS.NS", "INFY.NS", "SPY"]);
        assert_eq!(line_ids(listed), once);
    }

    #[test]
    fn cache_is_keyed_by_symbol_order() {
        assert_ne!(
            cache_path(&ids(&["AAPL", "MSFT"])),
            cache_path(&ids(&["MSFT", "AAPL"]))
        );
    }
}
