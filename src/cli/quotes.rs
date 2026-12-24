//! The `watch` rows and how they print.

use super::{OutputFormat, csv_escape, statusbar, symbols};
use anyhow::Result;
use serde::Serialize;
use stockwise_types::{Currency, InstrumentId, Price, Tick};
use stockwise_venues::{VenueError, quote_currency_known, route_venue};

/// Live quote row returned by `stockwise watch`. A symbol with no quote has only
/// `symbol`, `venue` and `error`.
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
    }
}

/// The terminal table, within 80 columns for share prices. Spread is in `--json` / `--csv`.
fn table(rows: &[QuoteRow]) -> String {
    let line = |cells: [&str; 7]| {
        let [symbol, venue, last, change, currency, bid, ask] = cells;
        format!("{symbol:<16} {venue:<8} {last:>12} {change:>8} {currency:<4} {bid:>12} {ask:>12}")
    };
    let mut out = line(["SYMBOL", "VENUE", "LAST", "CHG%", "CCY", "BID", "ASK"]);
    for r in rows.iter().filter(|r| r.error.is_none()) {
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
            &r.venue,
            &cell(&r.last),
            &change,
            &cell(&r.currency),
            &cell(&r.bid),
            &cell(&r.ask),
        ]));
    }
    out
}

fn csv_row(r: &QuoteRow) -> String {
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
    ]
    .join(",")
}

const CSV_HEADER: &str =
    "symbol,venue,last,bid,ask,spread,size,ts_ns,currency,prev_close,change_pct,error";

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
        OutputFormat::Human => println!("{}", table(rows)),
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

    fn row(symbol: &str, last: i64, prev: i64) -> QuoteRow {
        let id: InstrumentId = symbol.parse().unwrap();
        let px = |v| Price::from_mantissa(v, 2).unwrap();
        let tick = Tick {
            instrument: id.clone(),
            ts_ns: 1_700_000_000_000_000_000,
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
        assert!(table(&[row("AAPL", 10_077, 10_000)]).contains("+0.77%"));
        assert!(!table(&[row("AAPL", 100, 100)]).contains("+0"));
        for no_currency in ["^NSEI", "VOD.L"] {
            assert_eq!(row(no_currency, 100, 100).currency, None, "{no_currency}");
        }
        let text = table(&rows);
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
        assert_eq!(table(&[failed]).lines().count(), 1);
    }
}
