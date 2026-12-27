//! The `watch` rows and how they print.

use super::{OutputFormat, csv_escape, history::now_ns, statusbar, symbols};
use crate::cli::statusbar::Row;
use anyhow::Result;
use chrono::{DateTime, Local, SecondsFormat, TimeZone, Utc};
use serde::Serialize;
use stockwise_types::{Currency, InstrumentId, Price, Tick, fmt_age};
use stockwise_venues::{Quoted, VenueError, quote_currency_known, route_venue, venue_label};

/// Live quote row returned by `stockwise watch`. A symbol with no quote has only
/// `symbol`, `venue`, `source` and `error`.
#[derive(Debug, Clone, Serialize)]
pub struct QuoteRow {
    pub symbol: String,
    pub venue: String,
    pub last: Option<String>,
    pub bid: Option<String>,
    pub ask: Option<String>,
    pub spread: Option<String>,
    pub size: Option<String>,
    pub ts_ns: Option<i64>,
    pub currency: Option<String>,
    /// Previous close, or the price 24 hours ago on crypto venues.
    pub prev_close: Option<String>,
    pub change_pct: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Where the price is from, or was asked for.
    pub source: String,
    /// `ts_ns` for a reader: when the market made the price, in UTC. Crypto prices carry the time
    /// they were asked for.
    pub time: Option<String>,
    /// For a symbol whose source failed. Apart from `last`, so that nobody takes it for current.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_good: Option<LastGood>,
    /// Why the price is not from the source that the user chose.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_note: Option<String>,
}

impl QuoteRow {
    /// The row of a quote from the source that answered.
    pub(super) fn shown(id: &InstrumentId, quoted: &Quoted) -> Self {
        Self {
            venue: quoted.source.clone(),
            source: quoted.source.clone(),
            source_note: quoted.note.clone(),
            ..quote_row(id, &quoted.tick, quoted.prev)
        }
    }
}

/// The last price of a source that does not answer now. Only for showing.
#[derive(Debug, Clone, Serialize)]
pub struct LastGood {
    pub price: String,
    pub currency: Option<String>,
    /// When the market made it, in UTC.
    pub time: Option<String>,
    pub age_seconds: i64,
    /// When [`Self::age_seconds`] was right, in seconds since 1970.
    #[serde(skip)]
    pub aged_at: i64,
}

impl LastGood {
    fn new(row: &Row, now: i64) -> Option<Self> {
        Some(Self {
            price: row.last?.to_string(),
            currency: currency(&row.instrument()?),
            time: row.ts_ns.map(utc_time),
            age_seconds: row.age_secs(now)?,
            aged_at: now,
        })
    }

    /// Let it grow old until `now`: the other symbols can take a while.
    pub(super) fn age_until(&mut self, now: i64) {
        self.age_seconds += (now - self.aged_at).max(0);
        self.aged_at = now;
    }

    fn age(&self) -> String {
        fmt_age(self.age_seconds.saturating_mul(1_000_000_000))
    }
}

/// Whether `err` says nothing about the symbol itself, so that its last price still means something.
pub(super) fn source_failed(err: &VenueError) -> bool {
    matches!(
        err,
        VenueError::Http(_)
            | VenueError::Parse(_)
            | VenueError::RateLimited { .. }
            | VenueError::Disconnected(_)
            | VenueError::Timeout(_)
    )
}

/// The row of a symbol that failed, with its last good quote, and the warning about it. `seen` is a
/// quote from earlier in this run; else the one saved on disk is used.
pub(super) fn failed_with_last(
    id: &InstrumentId,
    err: &VenueError,
    seen: Option<Row>,
    now: i64,
) -> (QuoteRow, String) {
    let mut row = failed_row(id, err);
    let mut warning = row.error.clone().unwrap_or_default();
    if source_failed(err) {
        let last = seen.or_else(|| statusbar::last_good(id));
        row.last_good = last.and_then(|r| LastGood::new(&r, now));
    }
    if let Some(last) = &row.last_good {
        warning.push_str(&format!("; the last good price is {} old", last.age()));
    }
    (row, warning)
}

/// `2026-12-23T21:00:00Z`, for machines.
pub(super) fn utc_time(ts_ns: i64) -> String {
    DateTime::<Utc>::from_timestamp_nanos(ts_ns).to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Names each source of `prices` (venue and time) once, with the time of the oldest price.
pub(super) fn prices_note<'a, Tz: TimeZone>(
    prices: impl Iterator<Item = (&'a str, i64)>,
    tz: &Tz,
) -> Option<String>
where
    Tz::Offset: std::fmt::Display,
{
    let mut sources: Vec<&str> = Vec::new();
    let mut times = Vec::new();
    for (venue, ts_ns) in prices {
        if !sources.contains(&venue_label(venue)) {
            sources.push(venue_label(venue));
        }
        let time = DateTime::from_timestamp_nanos(ts_ns).with_timezone(tz);
        times.push((ts_ns, time.format("%d %b %H:%M").to_string()));
    }
    let (_, oldest) = times.iter().min()?;
    let same = times.iter().all(|(_, time)| time == oldest);
    let which = if same { "" } else { "oldest price " };
    Some(format!("{}, {which}{oldest}", sources.join(" and ")))
}

/// The hour of a price made today and the date of an older one, in the reader's time zone.
fn short_time<Tz: TimeZone>(ts_ns: i64, now_ns: i64, tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let local = |ns| DateTime::from_timestamp_nanos(ns).with_timezone(tz);
    let (made, now) = (local(ts_ns), local(now_ns));
    let format = if made.date_naive() == now.date_naive() {
        "%H:%M"
    } else {
        "%d %b"
    };
    made.format(format).to_string()
}

/// The main currency, also for a share the exchange quotes in pence. `None` for indices, which are
/// points, and for listings whose currency is unknown.
fn currency(id: &InstrumentId) -> Option<String> {
    (quote_currency_known(id) && !id.symbol().starts_with('^'))
        .then(|| id.infer_currency(Currency::USD).code().to_string())
}

/// The row for a quote and the price its change is measured from.
pub(super) fn quote_row(id: &InstrumentId, tick: &Tick, prev: Option<Price>) -> QuoteRow {
    QuoteRow {
        symbol: tick.instrument.to_string(),
        venue: route_venue(id).to_string(),
        last: Some(tick.last.to_string()),
        bid: tick.bid.map(|p| p.to_string()),
        ask: tick.ask.map(|p| p.to_string()),
        spread: tick.spread().map(|d| d.to_string()),
        size: Some(tick.size.as_decimal().to_string()),
        ts_ns: Some(tick.ts_ns),
        currency: currency(&tick.instrument),
        prev_close: prev.map(|p| p.to_string()),
        change_pct: prev
            .and_then(|p| statusbar::change_pct(tick.last.as_decimal(), p.as_decimal()))
            .map(|pct| pct.to_string()),
        error: None,
        source: route_venue(id).to_string(),
        time: Some(utc_time(tick.ts_ns)),
        last_good: None,
        source_note: None,
    }
}

/// The row that keeps a failed symbol visible in `--json` and `--csv`.
pub(super) fn failed_row(id: &InstrumentId, err: &VenueError) -> QuoteRow {
    QuoteRow {
        symbol: id.to_string(),
        venue: route_venue(id).to_string(),
        last: None,
        bid: None,
        ask: None,
        spread: None,
        size: None,
        ts_ns: None,
        currency: None,
        prev_close: None,
        change_pct: None,
        error: Some(symbols::plain_error(id, err)),
        source: route_venue(id).to_string(),
        time: None,
        last_good: None,
        source_note: None,
    }
}

/// The terminal table, within 80 columns for share prices. Spread is in `--json` / `--csv`.
fn table<Tz: TimeZone>(rows: &[QuoteRow], now_ns: i64, tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let line = |cells: [&str; 8]| {
        let [symbol, source, last, change, currency, bid, ask, time] = cells;
        format!(
            "{symbol:<16} {source:<8} {last:>12} {change:>8} {currency:<3} {bid:>10} {ask:>10} {time:>6}"
        )
    };
    let mut out = line([
        "SYMBOL", "SOURCE", "LAST", "CHG%", "CCY", "BID", "ASK", "TIME",
    ]);
    for r in rows {
        if let Some(last) = &r.last_good {
            let currency = last.currency.as_deref().unwrap_or("-");
            out.push_str(&format!(
                "\n{:<16} {:<8} {:>12} {:>8} {currency:<3} {:>28}",
                r.symbol,
                r.source,
                last.price,
                "-",
                format!("last good price, {} old", last.age())
            ));
        }
        if r.error.is_some() {
            continue;
        }
        let change = match &r.change_pct {
            Some(c) if !c.starts_with('-') && c.contains(|d| matches!(d, '1'..='9')) => {
                format!("+{c}%")
            }
            Some(c) => format!("{c}%"),
            None => "-".into(),
        };
        let cell = |v: &Option<String>| v.clone().unwrap_or_else(|| "-".into());
        out.push('\n');
        out.push_str(&line([
            &r.symbol,
            &r.source,
            &cell(&r.last),
            &change,
            &cell(&r.currency),
            &cell(&r.bid),
            &cell(&r.ask),
            &cell(&r.ts_ns.map(|ts| short_time(ts, now_ns, tz))),
        ]));
    }
    out
}

fn csv_row(r: &QuoteRow) -> String {
    let last_good = r.last_good.as_ref();
    let text = |v: &Option<String>| csv_escape(v.as_deref().unwrap_or(""));
    [
        csv_escape(&r.symbol),
        csv_escape(&r.venue),
        text(&r.last),
        text(&r.bid),
        text(&r.ask),
        text(&r.spread),
        text(&r.size),
        r.ts_ns.map(|t| t.to_string()).unwrap_or_default(),
        text(&r.currency),
        text(&r.prev_close),
        text(&r.change_pct),
        text(&r.error),
        csv_escape(&r.source),
        text(&r.time),
        last_good.map(|l| csv_escape(&l.price)).unwrap_or_default(),
        text(&last_good.and_then(|l| l.time.clone())),
        last_good
            .map(|l| l.age_seconds.to_string())
            .unwrap_or_default(),
        text(&last_good.and_then(|l| l.currency.clone())),
        text(&r.source_note),
    ]
    .join(",")
}

const CSV_HEADER: &str = "symbol,venue,last,bid,ask,spread,size,ts_ns,currency,prev_close,change_pct,error,source,time,last_good_price,last_good_time,last_good_age_seconds,last_good_currency,source_note";

pub(super) fn emit_quotes(
    format: OutputFormat,
    rows: &[QuoteRow],
    errors: &[String],
    include_csv_header: bool,
) -> Result<()> {
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(rows)?),
        OutputFormat::Csv => {
            if include_csv_header {
                println!("{CSV_HEADER}");
            }
            for r in rows {
                println!("{}", csv_row(r));
            }
        }
        OutputFormat::Human => println!("{}", table(rows, now_ns(), &Local)),
    }
    for e in errors {
        eprintln!("warning: {e}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use stockwise_types::{Qty, SessionState};

    const NOW_NS: i64 = 1_700_000_000_000_000_000;

    fn shown(rows: &[QuoteRow]) -> String {
        table(rows, NOW_NS, &Utc)
    }

    fn row(symbol: &str, last: i64, prev: i64) -> QuoteRow {
        let id: InstrumentId = symbol.parse().unwrap();
        let px = |v| Price::from_mantissa(v, 2).unwrap();
        let tick = Tick {
            instrument: id.clone(),
            ts_ns: NOW_NS,
            last: px(last),
            size: Qty::default(),
            bid: None,
            ask: None,
            session: SessionState::Regular,
        };
        quote_row(&id, &tick, Some(px(prev)))
    }

    #[test]
    fn rows_say_the_change_and_the_currency() {
        let rows = [
            row("AAPL", 10_200, 10_000),
            row("RELIANCE.NS", 9_900, 10_000),
        ];
        assert_eq!(rows[0].change_pct.as_deref(), Some("2.00"));
        assert_eq!(rows[0].currency.as_deref(), Some("USD"));
        assert_eq!(rows[1].change_pct.as_deref(), Some("-1.00"));
        assert_eq!(rows[1].currency.as_deref(), Some("INR"));
        assert!(shown(&[row("AAPL", 10_077, 10_000)]).contains("+0.77%"));
        assert!(!shown(&[row("AAPL", 100, 100)]).contains("+0.0"));
        for no_currency in ["^NSEI", "VOD.L"] {
            assert_eq!(row(no_currency, 100, 100).currency, None, "{no_currency}");
        }
        let text = shown(&rows);
        assert!(text.contains("+2.00%") && text.contains("-1.00%"), "{text}");
        assert!(text.lines().all(|l| l.chars().count() <= 80), "{text}");
    }

    #[test]
    fn a_failed_symbol_stays_in_machine_output_only() {
        let id: InstrumentId = "ZZZZ".parse().unwrap();
        let failed = failed_row(&id, &VenueError::NotFound("404".into()));
        let json = serde_json::to_value(&failed).unwrap();
        assert!(
            json["last"].is_null() && json["error"].is_string(),
            "{json}"
        );
        let good = serde_json::to_value(row("AAPL", 1, 1)).unwrap();
        assert!(good.get("error").is_none(), "{good}");
        assert!(csv_row(&failed).starts_with("AUTO:ZZZZ,yahoo,,,,,,,,,,"));
        assert_eq!(shown(&[failed]).lines().count(), 1);
    }

    #[test]
    fn rows_say_the_source_and_when_the_price_was_made() {
        // 14 November 2023, 22:13:20 UTC.
        let rows = [row("AAPL", 101, 100), row("BTC-USD", 101, 100)];
        let json = serde_json::to_value(&rows).unwrap();
        assert_eq!(json[0]["source"], "yahoo");
        assert_eq!(json[1]["source"], "coinbase");
        assert_eq!(json[0]["time"], "2023-11-14T22:13:20Z");
        assert!(CSV_HEADER.contains(",error,source,time"));
        let csv = csv_row(&rows[0]);
        assert!(csv.ends_with(",yahoo,2023-11-14T22:13:20Z,,,,,"), "{csv}");
        assert_eq!(csv.split(',').count(), CSV_HEADER.split(',').count());

        let text = shown(&rows);
        let mut lines = text.lines();
        let header = lines.next().unwrap();
        assert!(
            header.contains("SOURCE") && header.ends_with("TIME"),
            "{header}"
        );
        assert!(lines.next().unwrap().ends_with(" 22:13"), "{text}");
        // A day later the hour alone would look like today's.
        let text = table(&rows, NOW_NS + 86_400_000_000_000, &Utc);
        assert!(text.lines().nth(1).unwrap().ends_with("14 Nov"), "{text}");
        assert!(text.lines().all(|l| l.chars().count() <= 80), "{text}");
    }

    #[test]
    fn a_failed_row_names_the_source_that_failed_and_no_time() {
        let id: InstrumentId = "ZZZZ".parse().unwrap();
        let failed = failed_row(&id, &VenueError::Timeout("yahoo".into()));
        let json = serde_json::to_value(&failed).unwrap();
        assert_eq!(json["source"], "yahoo");
        assert!(json["time"].is_null(), "{json}");
    }

    #[test]
    fn a_failed_source_leaves_the_last_good_price_apart_from_current_ones() {
        let id: InstrumentId = "VOD.L".parse().unwrap();
        let unit = stockwise_types::QuoteUnit::from_feed("GBp").unwrap();
        let tick = Tick {
            instrument: id.clone().with_unit(unit),
            ts_ns: NOW_NS,
            last: Price::from_mantissa(1_267, 3).unwrap(),
            size: Qty::default(),
            bid: None,
            ask: None,
            session: SessionState::Regular,
        };
        let now = NOW_NS / 1_000_000_000 + 3 * 3600;
        let seen = Row::quoted(&id, &tick, None, now);
        let slow = VenueError::Timeout("yahoo".into());
        let (row, warning) = failed_with_last(&id, &slow, Some(seen.clone()), now);
        assert!(
            warning.ends_with("; the last good price is 3h old"),
            "{warning}"
        );
        assert_eq!(row.last, None);
        assert_eq!(row.currency, None);
        let last = row.last_good.as_ref().unwrap();
        assert_eq!(last.price, "1.267");
        assert_eq!(last.currency.as_deref(), Some("GBP"));
        assert_eq!(last.age_seconds, 3 * 3600);
        let csv = csv_row(&row);
        assert!(
            csv.ends_with(",yahoo,,1.267,2023-11-14T22:13:20Z,10800,GBP,"),
            "{csv}"
        );
        assert_eq!(csv.split(',').count(), CSV_HEADER.split(',').count());
        // Other symbols took an hour. Asked twice, the hour counts once.
        let mut later = last.clone();
        for _ in 0..2 {
            later.age_until(now + 3600);
        }
        assert_eq!(later.age_seconds, 4 * 3600);
        let text = shown(&[row]);
        assert!(text.ends_with("last good price, 3h old"), "{text}");
        assert!(text.lines().all(|l| l.chars().count() <= 80), "{text}");

        // The source answered: it has no such symbol, so an old price of it says nothing.
        let gone = VenueError::NotFound("404".into());
        let (row, warning) = failed_with_last(&id, &gone, Some(seen), now);
        assert!(row.last_good.is_none() && !warning.contains("last good"));
    }

    #[test]
    fn a_note_names_each_source_once_and_the_oldest_price() {
        const MINUTE_NS: i64 = 60_000_000_000;
        let note = |prices: &[(&str, i64)]| prices_note(prices.iter().copied(), &Utc);
        assert_eq!(note(&[]), None);
        assert_eq!(
            note(&[("yahoo", NOW_NS)]).unwrap(),
            "Yahoo Finance, 14 Nov 22:13"
        );
        assert_eq!(
            note(&[
                ("yahoo", NOW_NS),
                ("yahoo", NOW_NS - 30 * MINUTE_NS),
                ("coinbase", NOW_NS),
            ])
            .unwrap(),
            "Yahoo Finance and Coinbase, oldest price 14 Nov 21:43"
        );
    }
}
