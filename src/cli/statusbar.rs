//! `stockwise statusbar`: each symbol's price and change on one line for tmux,
//! waybar, sketchybar and starship.
//!
//! Status bars run this every few seconds, so it answers from a small cache and
//! goes to the network at most once per [`FRESH_SECS`]. A failed fetch never
//! replaces a good cached quote; the old quote is shown marked stale.

use crate::cli::error::bail_invalid;
use crate::cli::{OutputFormat, csv_escape};
use anyhow::{Context, Result};
use chrono::{DateTime, Local, TimeZone};
use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use stockwise_types::{InstrumentId, private_fs};
use stockwise_venues::{KeylessRouter, MarketFeed, VenueError, route_venue};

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
}

impl Row {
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

fn cache_path(ids: &[InstrumentId]) -> PathBuf {
    // Order matters: it is the order on the line.
    let key: Vec<String> = ids.iter().map(ToString::to_string).collect();
    // FNV-1a 64-bit hash keeps cache paths short, safe, and keyed by the exact symbol list.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in key.join(",").bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let name = format!("statusbar-{hash:016x}.json");
    dirs::cache_dir()
        .map(|d| d.join("stockwise").join(&name))
        .unwrap_or_else(|| PathBuf::from(format!(".stockwise-{name}")))
}

fn read_cache(path: &Path) -> Option<Cache> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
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

/// Fetch every symbol at once. Failed symbols keep their cached quote, marked
/// stale. Errors only when there is no quote at all to show.
async fn refresh<F>(feed: Arc<F>, ids: &[InstrumentId], path: &Path, now: i64) -> Result<Vec<Row>>
where
    F: MarketFeed + 'static,
{
    let tasks: Vec<_> = ids
        .iter()
        .map(|id| {
            let (feed, id) = (Arc::clone(&feed), id.clone());
            tokio::spawn(async move {
                tokio::time::timeout(FETCH_TIMEOUT, feed.fetch_quote_with_prev_close(&id))
                    .await
                    .unwrap_or_else(|_| Err(VenueError::Timeout(format!("quote for {id}"))))
            })
        })
        .collect();

    let mut quotes = Vec::with_capacity(tasks.len());
    for task in tasks {
        quotes.push(task.await.context("quote task failed")?);
    }
    // Read after fetching, so quotes another pane saved meanwhile are not overwritten.
    let old = read_cache(path).unwrap_or_default().rows;
    let mut rows = Vec::with_capacity(ids.len());
    let mut errors = Vec::new();
    let mut first_error = None;
    for (id, quote) in ids.iter().zip(quotes) {
        let key = id.to_string();
        rows.push(match quote {
            Ok((tick, prev)) => Row {
                id: key,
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
            },
            Err(err) => {
                errors.push(format!("{id}: {err}"));
                first_error.get_or_insert(err);
                match old.iter().find(|r| r.id == key && r.last.is_some()) {
                    Some(row) => Row {
                        stale: true,
                        ..row.clone()
                    },
                    None => Row {
                        id: key,
                        symbol: id.symbol().to_string(),
                        venue: route_venue(id).to_string(),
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
    for error in &errors {
        eprintln!("warning: {error}");
    }
    write_cache(
        path,
        &Cache {
            attempted_at: now,
            rows: rows.clone(),
        },
    );
    Ok(rows)
}

/// The cached rows while they are fresh, without building a feed; else a [`refresh`].
async fn load<F>(
    feed: impl FnOnce() -> Result<F>,
    ids: &[InstrumentId],
    path: &Path,
    now: i64,
) -> Result<Vec<Row>>
where
    F: MarketFeed + 'static,
{
    match read_cache(path).filter(|c| is_fresh(c, now)) {
        Some(cache) => Ok(cache.rows),
        None => refresh(Arc::new(feed()?), ids, path, now).await,
    }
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

/// `(stale, as of 03 Jan 14:05)`, from the oldest quote that could not be refreshed.
fn stale_note<Tz: TimeZone>(rows: &[Row], tz: &Tz) -> Option<String>
where
    Tz::Offset: std::fmt::Display,
{
    let oldest = rows
        .iter()
        .filter(|r| r.stale)
        .map(|r| r.fetched_at)
        .min()?;
    let when = DateTime::from_timestamp(oldest, 0)?.with_timezone(tz);
    Some(format!("(stale, as of {})", when.format("%d %b %H:%M")))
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

fn plain_line<Tz: TimeZone>(rows: &[Row], pct_only: bool, tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let mut out = line(rows, pct_only, str::to_string, |_, t| t);
    if let Some(note) = stale_note(rows, tz) {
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

fn tooltip<Tz: TimeZone>(rows: &[Row], pct_only: bool, tz: &Tz) -> String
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
    lines.extend(stale_note(rows, tz));
    lines.join("\n")
}

/// Render `rows` for a status bar. Pure: everything comes from the arguments.
fn render<Tz: TimeZone>(
    rows: &[Row],
    format: Option<StatusbarFormat>,
    pct_only: bool,
    tz: &Tz,
) -> String
where
    Tz::Offset: std::fmt::Display,
{
    // A bar has one colour and class: the first symbol's.
    let first = Direction::of(rows.first().and_then(Row::change_pct));
    let stale = rows.iter().any(|r| r.stale);
    match format {
        None | Some(StatusbarFormat::Starship) => plain_line(rows, pct_only, tz),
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
            if let Some(note) = stale_note(rows, tz) {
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
                "text": pango_escape(&plain_line(rows, pct_only, tz)),
                "tooltip": pango_escape(&tooltip(rows, pct_only, tz)),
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
                sh_quote(&plain_line(rows, pct_only, tz))
            )
        }
    }
}

/// The `--json` row. `--pct-only` leaves every price field out.
fn json_row(row: &Row, pct_only: bool) -> serde_json::Value {
    let mut out = serde_json::json!({
        "symbol": row.id,
        "venue": row.venue,
        "change_pct": row.change_pct(),
        "change_basis": if row.is_24h() { "24h" } else { "previous_close" },
        "stale": row.stale,
    });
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

fn csv(rows: &[Row], pct_only: bool) -> String {
    let mut out = String::from(
        "symbol,venue,last,bid,ask,spread,size,ts_ns,prev_close,change_pct,change_basis,stale",
    );
    for row in rows {
        let v = json_row(row, pct_only);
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

/// Execute `stockwise statusbar`.
pub async fn run_statusbar(
    symbols: &[String],
    format: Option<StatusbarFormat>,
    pct_only: bool,
    output: OutputFormat,
) -> Result<()> {
    if format.is_some() && output != OutputFormat::Human {
        bail_invalid!("`--format` cannot be combined with `--json` or `--csv`");
    }
    let mut ids = super::runtime::parse_ids(&super::runtime::default_symbols_or_fallback(symbols))?;
    ids.truncate(MAX_SYMBOLS);
    let path = cache_path(&ids);
    let now = chrono::Utc::now().timestamp();
    let router = || KeylessRouter::new().context("failed to initialize keyless feed router");
    let rows = load(router, &ids, &path, now).await?;
    match output {
        OutputFormat::Human => println!("{}", render(&rows, format, pct_only, &Local)),
        OutputFormat::Json => {
            let out: Vec<_> = rows.iter().map(|r| json_row(r, pct_only)).collect();
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        OutputFormat::Csv => println!("{}", csv(&rows, pct_only)),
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
            // `BAD` always fails; everything fails while `down`.
            if self.down.load(Ordering::SeqCst) || instrument.symbol() == "BAD" {
                return Err(VenueError::Disconnected("offline".into()));
            }
            Ok(Tick {
                instrument: instrument.clone(),
                ts_ns: 1,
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

    fn temp_path(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "stockwise-statusbar-{}-{name}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        path
    }

    fn row(symbol: &str, venue: &str, last: Decimal, prev: Option<Decimal>) -> Row {
        Row {
            id: format!("AUTO:{symbol}"),
            symbol: symbol.into(),
            venue: venue.into(),
            last: Some(last),
            prev,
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
        render(rows, format, pct_only, &Utc)
    }

    #[test]
    fn up_down_flat_and_unknown_in_every_format() {
        let rows = sample();
        let plain = "AAPL 101 +1.00% | BTC-USD 99 -1.00% 24h | FLAT 100.001 +0.00% | NEW 5.5";
        assert_eq!(show(&rows, None, false), plain);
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
             FLAT 100.001 +0.00% since previous close\nNEW 5.5 change unknown"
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
            "AAPL +1.00% | BTC-USD -1.00% 24h | FLAT +0.00% | NEW —"
        );
        for out in [
            show(&rows, Some(StatusbarFormat::Waybar), true),
            serde_json::to_string(&rows.iter().map(|r| json_row(r, true)).collect::<Vec<_>>())
                .unwrap(),
            csv(&rows, true),
        ] {
            for price in ["101", "99", "100.001", "5.5"] {
                assert!(!out.contains(price), "{price} in {out}");
            }
        }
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

        let rows = refresh(Arc::clone(&feed), &list, &path, NOW).await.unwrap();
        assert_eq!(show(&rows, None, false), "AAPL 101 | BAD n/a");

        feed.down.store(true, Ordering::SeqCst);
        let rows = refresh(Arc::clone(&feed), &list, &path, NOW + 60)
            .await
            .unwrap();
        assert_eq!(
            show(&rows, None, false),
            "AAPL 101 | BAD n/a (stale, as of 14 Nov 22:13)"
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
        let _ = std::fs::remove_file(&path);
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
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn cache_is_keyed_by_symbol_order() {
        assert_ne!(
            cache_path(&ids(&["AAPL", "MSFT"])),
            cache_path(&ids(&["MSFT", "AAPL"]))
        );
    }
}
