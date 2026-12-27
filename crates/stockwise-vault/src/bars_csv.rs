//! Bars from a CSV file of the user, such as one that [`Vault::export_bars_csv`] wrote. A row that
//! is not clear is refused with its line number; nothing is guessed or repaired.
//!
//! [`Vault::export_bars_csv`]: crate::Vault::export_bars_csv

use crate::{SegmentKind, series_key};
use chrono::{DateTime, NaiveDate, NaiveDateTime};
use rust_decimal::Decimal;
use stockwise_bus::hours;
use stockwise_types::{Bar, InstrumentId, Price, QuoteUnit};

const SEC_NS: i64 = 1_000_000_000;
const DAY_NS: i64 = 86_400 * SEC_NS;

/// What the numbers of a file mean; the file itself does not say.
#[derive(Debug, Clone, Copy)]
pub struct CsvBars<'a> {
    /// The listing the bars are of.
    pub instrument: &'a InstrumentId,
    /// Daily or one-minute bars.
    pub kind: SegmentKind,
    /// Unit of the prices, for a listing whose symbol does not settle its currency.
    pub unit: Option<QuoteUnit>,
    /// Now; a bar cannot open later.
    pub now_ns: i64,
}

/// A row that was refused, or the first line when the columns are wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadRow {
    /// Line in the file, from 1.
    pub line: usize,
    /// What is wrong with it.
    pub reason: String,
}

/// Bars read from a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadBars {
    /// The bars, oldest first.
    pub bars: Vec<Bar>,
    /// Names of the columns that were not used.
    pub unused: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Column {
    Instrument,
    OpenNs,
    CloseNs,
    Time,
    Open,
    High,
    Low,
    Close,
    Volume,
}

fn column(name: &str) -> Option<Column> {
    Some(match name.trim().to_ascii_lowercase().as_str() {
        "instrument" => Column::Instrument,
        "open_ts_ns" => Column::OpenNs,
        "close_ts_ns" => Column::CloseNs,
        "date" | "time" | "datetime" | "timestamp" => Column::Time,
        "open" => Column::Open,
        "high" => Column::High,
        "low" => Column::Low,
        "close" => Column::Close,
        "volume" => Column::Volume,
        _ => return None,
    })
}

/// The cells of one line. Quotes can hold a comma, but not a line break.
fn cells(line: &str) -> Result<Vec<String>, String> {
    let mut cells = vec![String::new()];
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        let cell = cells.last_mut().ok_or("no cell")?;
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                cell.push('"');
            }
            '"' => quoted = !quoted,
            ',' if !quoted => cells.push(String::new()),
            c => cell.push(c),
        }
    }
    if quoted {
        return Err("a quote is not closed".to_string());
    }
    Ok(cells.iter().map(|c| c.trim().to_string()).collect())
}

fn time_of_day(text: &str) -> bool {
    let text = text.trim_start_matches(['T', ' ']);
    // The day counts as written, so a time zone after the time changes nothing.
    text.is_empty()
        || text
            .get(..5)
            .is_some_and(|t| chrono::NaiveTime::parse_from_str(t, "%H:%M").is_ok())
}

/// Last nanosecond of the daily bar of a date without times, which opens at `open_ts_ns`. It ends when its
/// exchange closes, so that rules do not see what another market did later that day. The whole day
/// counts for coins and where the hours are not known.
fn day_end_ns(instrument: &InstrumentId, open_ts_ns: i64) -> i64 {
    let session = hours::session_ns(instrument, open_ts_ns.div_euclid(DAY_NS));
    let end = session.map_or(open_ts_ns.saturating_add(DAY_NS), |session| session.end);
    end - 1
}

/// Opening time of a daily bar: midnight UTC of the day as it is written.
fn day_ns(text: &str) -> Result<i64, String> {
    let day = text
        .get(..10)
        .and_then(|day| NaiveDate::parse_from_str(day, "%Y-%m-%d").ok())
        .filter(|_| time_of_day(&text[10..]))
        .ok_or_else(|| format!("`{text}` is not a date such as 2026-01-31"))?;
    day.and_hms_opt(0, 0, 0)
        .and_then(|t| t.and_utc().timestamp_nanos_opt())
        .ok_or_else(|| format!("the date {text} is out of range"))
}

/// Opening time of a minute bar, which needs a time zone.
fn minute_ns(text: &str) -> Result<i64, String> {
    let joined = text.replacen(' ', "T", 1);
    let zoned = ["%Y-%m-%dT%H:%M:%S%.f%#z", "%Y-%m-%dT%H:%M%#z"]
        .iter()
        .find_map(|format| DateTime::parse_from_str(&joined, format).ok());
    if let Some(time) = zoned {
        return time
            .timestamp_nanos_opt()
            .ok_or_else(|| format!("the time {text} is out of range"));
    }
    let without = ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"]
        .iter()
        .any(|format| NaiveDateTime::parse_from_str(&joined, format).is_ok());
    Err(if without {
        format!("`{text}` has no time zone; write one, such as {text}Z for UTC or {text}+05:30")
    } else {
        format!("`{text}` is not a time such as 2026-01-31T09:30:00-05:00")
    })
}

struct Reader<'a> {
    about: CsvBars<'a>,
    columns: Vec<Option<Column>>,
}

impl Reader<'_> {
    fn has(&self, wanted: Column) -> bool {
        self.columns.contains(&Some(wanted))
    }

    fn header(&self, names: &[String]) -> Result<(), String> {
        for (i, column) in self.columns.iter().enumerate() {
            let Some(column) = column else { continue };
            if self.columns[..i].contains(&Some(*column)) {
                return Err(if *column == Column::Time {
                    "there is more than one column with a date or time; keep one".to_string()
                } else {
                    format!("the column `{}` is there twice", names[i])
                });
            }
        }
        let missing: Vec<&str> = [
            (Column::Open, "open"),
            (Column::High, "high"),
            (Column::Low, "low"),
            (Column::Close, "close"),
            (Column::Volume, "volume"),
        ]
        .into_iter()
        .filter(|(column, _)| !self.has(*column))
        .map(|(_, name)| name)
        .chain((!self.has(Column::OpenNs) && !self.has(Column::Time)).then_some("date"))
        .collect();
        if !missing.is_empty() {
            return Err(format!(
                "the first line has to name the columns, separated by commas, and these are missing: {}",
                missing.join(", ")
            ));
        }
        if self.has(Column::OpenNs) && self.has(Column::Time) {
            return Err("there is more than one column with a date or time; keep one".to_string());
        }
        Ok(())
    }

    fn row(&self, line: &str) -> Result<Bar, String> {
        let cells = cells(line)?;
        if cells.len() != self.columns.len() {
            return Err(format!(
                "{} values for {} columns",
                cells.len(),
                self.columns.len()
            ));
        }
        let cell = |wanted: Column| {
            let at = self.columns.iter().position(|c| *c == Some(wanted));
            at.map_or("", |at| cells[at].as_str())
        };
        let number = |column: Column, name: &str| {
            let text = cell(column);
            if text.is_empty() {
                return Err(format!("no {name}"));
            }
            Decimal::from_str_exact(text)
                .map_err(|_| format!("the {name} `{text}` is not a number"))
        };
        let price = |column: Column, name: &str| {
            let value = number(column, name)?;
            if value <= Decimal::ZERO {
                return Err(format!("the {name} {value} is not above zero"));
            }
            let main = match self.about.unit {
                Some(unit) => unit.to_main(value),
                None => Some(value),
            };
            main.and_then(|v| Price::try_new(v).ok())
                .ok_or_else(|| format!("the {name} {value} is out of range"))
        };
        let nanos = |column: Column, name: &str| {
            let text = cell(column);
            text.parse::<i64>()
                .map_err(|_| format!("`{text}` in `{name}` is not a time in nanoseconds"))
        };

        let CsvBars {
            instrument,
            kind,
            unit,
            now_ns,
        } = self.about;
        if self.has(Column::Instrument) {
            let text = cell(Column::Instrument);
            if text.parse::<InstrumentId>().ok().as_ref() != Some(instrument) {
                return Err(format!("this row is of `{text}`, not of {instrument}"));
            }
        }
        let daily = kind == SegmentKind::Bars1d;
        let open_ts_ns = if self.has(Column::OpenNs) {
            nanos(Column::OpenNs, "open_ts_ns")?
        } else {
            match cell(Column::Time) {
                "" => return Err("no date".to_string()),
                text if daily => day_ns(text)?,
                text => minute_ns(text)?,
            }
        };
        let span = if daily { DAY_NS } else { 60 * SEC_NS };
        let close_ts_ns = if self.has(Column::CloseNs) {
            nanos(Column::CloseNs, "close_ts_ns")?
        } else if daily && self.has(Column::Time) {
            day_end_ns(instrument, open_ts_ns)
        } else {
            open_ts_ns.saturating_add(span - 1)
        };
        // Midnight UTC can still be ahead where the day has already ended.
        let latest = now_ns.saturating_add(if daily { 14 * 3_600 * SEC_NS } else { 0 });
        if open_ts_ns > latest {
            return Err("the date is in the future".to_string());
        }
        if close_ts_ns < open_ts_ns {
            return Err("the bar ends before it starts".to_string());
        }
        if close_ts_ns - open_ts_ns > span {
            return Err(format!(
                "the bar is longer than one {}",
                if daily {
                    "day"
                } else {
                    "minute; for daily bars use `--resolution 1d`"
                }
            ));
        }

        let (open, high) = (
            price(Column::Open, "open price")?,
            price(Column::High, "high price")?,
        );
        let (low, close) = (
            price(Column::Low, "low price")?,
            price(Column::Close, "close price")?,
        );
        if high < low {
            return Err("the high is below the low".to_string());
        }
        for (name, value) in [("open", open), ("close", close)] {
            if value > high || value < low {
                return Err(format!("the {name} is not between the low and the high"));
            }
        }
        let volume = number(Column::Volume, "volume")?;
        if volume < Decimal::ZERO {
            return Err(format!("the volume {volume} is below zero"));
        }
        let bar = Bar {
            instrument: match unit {
                Some(unit) => instrument.clone().with_unit(unit),
                None => instrument.clone(),
            },
            open_ts_ns,
            close_ts_ns,
            open,
            high,
            low,
            close,
            volume,
        };
        bar.validate().map_err(|e| e.to_string())?;
        crate::infer_bars_scales(std::slice::from_ref(&bar))
            .map_err(|_| "a number has too many digits".to_string())?;
        Ok(bar)
    }

    /// Whether a bar may follow the one that opened at `before`.
    fn follows(&self, before: i64, open: i64) -> Result<(), String> {
        let kind = self.about.kind;
        if series_key(kind, open) == series_key(kind, before) {
            return Err(if kind == SegmentKind::Bars1d {
                "this date is there twice; for minute bars use `--resolution 1m`".to_string()
            } else {
                "this time is there twice".to_string()
            });
        }
        if open < before {
            return Err(
                "this row is older than one above it; the oldest row has to come first".to_string(),
            );
        }
        if kind == SegmentKind::Bars1m && open - before < 60 * SEC_NS {
            return Err("this bar starts less than a minute after the one above it".to_string());
        }
        Ok(())
    }
}

/// Read every bar of the CSV `text`, or name each row that cannot be used. The first line names the
/// columns: the ones of an exported file, or a date or time, `open`, `high`, `low`, `close` and
/// `volume`, in any order.
pub fn read_bars_csv(text: &str, about: CsvBars<'_>) -> Result<ReadBars, Vec<BadRow>> {
    let bad = |line: usize, reason: String| BadRow { line, reason };
    // Spreadsheets put an invisible mark in front.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = (1..)
        .zip(text.lines())
        .filter(|(_, line)| !line.trim().is_empty());
    let Some((first, header)) = lines.next() else {
        return Err(vec![bad(1, "the file is empty".to_string())]);
    };
    let names = cells(header).map_err(|reason| vec![bad(first, reason)])?;
    let reader = Reader {
        about,
        columns: names.iter().map(|name| column(name)).collect(),
    };
    reader
        .header(&names)
        .map_err(|reason| vec![bad(first, reason)])?;

    let (mut bars, mut refused) = (Vec::<Bar>::new(), Vec::new());
    let mut newest: Option<i64> = None;
    for (line, row) in lines {
        let read = reader.row(row).and_then(|bar| {
            newest.map_or(Ok(()), |before| reader.follows(before, bar.open_ts_ns))?;
            Ok(bar)
        });
        match read {
            Ok(bar) => {
                newest = Some(bar.open_ts_ns);
                bars.push(bar);
            }
            Err(reason) => refused.push(bad(line, reason)),
        }
    }
    if !refused.is_empty() {
        return Err(refused);
    }
    if bars.is_empty() {
        return Err(vec![bad(
            first,
            "there are no rows below this line".to_string(),
        )]);
    }
    let unused = names
        .into_iter()
        .zip(&reader.columns)
        .filter(|(_, column)| column.is_none())
        .map(|(name, _)| name)
        .collect();
    Ok(ReadBars { bars, unused })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    /// 2026-06-01.
    const NOW: i64 = 20_605 * DAY_NS;
    const HEAD: &str = "date,open,high,low,close,volume\n";

    fn read_as(
        symbol: &str,
        kind: SegmentKind,
        unit: Option<&str>,
        text: &str,
    ) -> Result<ReadBars, Vec<BadRow>> {
        let about = CsvBars {
            instrument: &symbol.parse().unwrap(),
            kind,
            unit: unit.map(|u| QuoteUnit::from_feed(u).unwrap()),
            now_ns: NOW,
        };
        read_bars_csv(text, about)
    }

    fn daily(text: &str) -> Result<ReadBars, Vec<BadRow>> {
        read_as("AAPL", SegmentKind::Bars1d, None, text)
    }

    /// The only complaint about `rows` below a good header.
    fn refused(kind: SegmentKind, rows: &str) -> (usize, String) {
        let mut bad = read_as("AAPL", kind, None, &format!("{HEAD}{rows}")).unwrap_err();
        assert_eq!(bad.len(), 1, "{bad:?}");
        let bad = bad.remove(0);
        (bad.line, bad.reason)
    }

    #[test]
    fn columns_are_found_by_name_and_the_unused_ones_are_named() {
        let text = "\u{feff}Volume,Date,Adj Close,Close,Low,High,\"Open\"\r\n\
                    7,2026-01-05,9,10.5,10,12.25,11\r\n\r\n\
                    \"8\",2026-01-06 00:00:00-05:00,9,10.5,10,12.25,11\r\n";
        let read = daily(text).unwrap();
        assert_eq!(read.unused, ["Adj Close"]);
        let bar = &read.bars[0];
        let prices = [bar.open, bar.high, bar.low, bar.close].map(|p| p.as_decimal());
        assert_eq!(prices, [dec!(11), dec!(12.25), dec!(10), dec!(10.5)]);
        assert_eq!(bar.volume, dec!(7));
        // The day as written, whatever its time zone.
        assert_eq!(read.bars[1].open_ts_ns - bar.open_ts_ns, DAY_NS);
    }

    #[test]
    fn a_day_without_times_ends_when_its_exchange_closes() {
        const HOUR_NS: i64 = 3_600 * SEC_NS;
        for (symbol, winter, summer) in [
            ("AAPL", 21 * HOUR_NS, 20 * HOUR_NS),
            ("INFY.NS", 10 * HOUR_NS, 10 * HOUR_NS),
            ("7203.T", 13 * HOUR_NS / 2, 13 * HOUR_NS / 2),
            ("BTC-USD", DAY_NS, DAY_NS),
        ] {
            let text = format!("{HEAD}2025-07-01,1,1,1,1,5\n2026-01-05,1,1,1,1,5\n");
            let read = read_as(symbol, SegmentKind::Bars1d, None, &text).unwrap();
            let lengths: Vec<i64> = read
                .bars
                .iter()
                .map(|b| b.close_ts_ns + 1 - b.open_ts_ns)
                .collect();
            assert_eq!(lengths, [summer, winter], "{symbol}");
        }
    }

    #[test]
    fn every_bad_row_is_named_with_its_line() {
        let rows = "2026-01-05,1,2,1,2,5\n\
                    2026-01-06,1,2,1,,5\n\
                    \n\
                    2026-01-07,1,1,2,1,5\n\
                    2026-01-05,1,2,1,2,5\n\
                    2026-01-08,1,2,1,2,5\n\
                    2026-01-07,1,2,1,2,5\n";
        let bad = daily(&format!("{HEAD}{rows}")).unwrap_err();
        let found: Vec<_> = bad.iter().map(|b| (b.line, b.reason.as_str())).collect();
        assert_eq!(found.len(), 4, "{found:?}");
        assert_eq!(found[0], (3, "no close price"));
        assert_eq!(found[1], (5, "the high is below the low"));
        assert!(found[2].0 == 6 && found[2].1.contains("twice"), "{found:?}");
        assert!(found[3].0 == 8 && found[3].1.contains("older"), "{found:?}");
    }

    #[test]
    fn a_row_that_is_not_clear_is_refused() {
        for (row, why) in [
            ("2026-01-05,1,2,1,2", "5 values for 6 columns"),
            ("2026-01-05,1,2,1,2,", "no volume"),
            ("2026-01-05,1,2,1,2,-1", "below zero"),
            ("2026-01-05,0,2,0,2,5", "not above zero"),
            ("2026-01-05,1,2,1,n/a,5", "not a number"),
            ("2026-01-05,\"1,000\",2,1,2,5", "not a number"),
            ("2026-01-05,3,2,1,2,5", "the open is not between"),
            ("2026-01-05,1,2,1,2.1,5", "the close is not between"),
            ("05/01/2026,1,2,1,2,5", "not a date"),
            ("2026-02-30,1,2,1,2,5", "not a date"),
            ("2026-01-05x,1,2,1,2,5", "not a date"),
            (",1,2,1,2,5", "no date"),
            ("2026-06-03,1,2,1,2,5", "in the future"),
            ("2026-01-05,1,2,1,\"2,5", "quote"),
            (
                "2026-01-05,1,2,1,1.2345678901234567890123,5",
                "too many digits",
            ),
        ] {
            let (line, reason) = refused(SegmentKind::Bars1d, row);
            assert!(line == 2 && reason.contains(why), "{row}: {reason}");
        }
    }

    #[test]
    fn a_header_that_does_not_name_every_column_is_refused() {
        for (header, why) in [
            ("2026-01-05,1,2,1,2,5", "the first line has to name"),
            ("date,open,high,low,volume", "missing: close"),
            ("open,high,low,close,volume", "missing: date"),
            ("date,open,high,low,close", "missing: volume"),
            ("date;open;high;low;close;volume", "separated by commas"),
            (
                "date,time,open,high,low,close,volume",
                "more than one column",
            ),
            ("date,open,open,high,low,close,volume", "twice"),
        ] {
            let bad = daily(&format!("{header}\n2026-01-05,1,2,1,2,5\n")).unwrap_err();
            assert_eq!(bad.len(), 1, "{bad:?}");
            assert!(bad[0].line == 1 && bad[0].reason.contains(why), "{bad:?}");
        }
        assert_eq!(daily("").unwrap_err()[0].reason, "the file is empty");
        assert!(daily(HEAD).unwrap_err()[0].reason.contains("no rows"));
    }

    #[test]
    fn minutes_need_a_time_zone_and_a_minute_each() {
        let minute = SegmentKind::Bars1m;
        let rows = "2026-01-05T09:30:00-05:00,1,2,1,2,5\n\
                    2026-01-05 14:31Z,1,2,1,2,5\n\
                    2026-01-05 20:02:00+05:30,1,2,1,2,5\n";
        let read = read_as("AAPL", minute, None, &format!("{HEAD}{rows}")).unwrap();
        let first = read.bars[0].open_ts_ns;
        assert_eq!(first, (20_458 * 86_400 + 14 * 3_600 + 30 * 60) * SEC_NS);
        let after: Vec<i64> = read.bars.iter().map(|b| b.open_ts_ns - first).collect();
        assert_eq!(after, [0, 60 * SEC_NS, 120 * SEC_NS]);

        let row = |time: &str| format!("{time},1,2,1,2,5\n");
        let (_, reason) = refused(minute, &row("2026-01-05 09:30:00"));
        assert!(reason.contains("no time zone"), "{reason}");
        let (_, reason) = refused(minute, &row("2026-01-05"));
        assert!(reason.contains("not a time"), "{reason}");
        let close = row("2026-01-05T09:30:00Z") + &row("2026-01-05T09:30:30Z");
        let (line, reason) = refused(minute, &close);
        assert!(
            line == 3 && reason.contains("less than a minute"),
            "{reason}"
        );
        // Intraday rows taken for days.
        let day = row("2026-01-05T09:30:00Z") + &row("2026-01-05T09:31:00Z");
        let (_, reason) = refused(SegmentKind::Bars1d, &day);
        assert!(reason.contains("--resolution 1m"), "{reason}");
    }

    #[test]
    fn daily_bars_of_an_export_are_not_taken_for_minutes() {
        let text = "instrument,open_ts_ns,close_ts_ns,open,high,low,close,volume\n\
                    AUTO:AAPL,1767623400000000000,1767646799999999999,1,2,1,2,5\n";
        assert_eq!(daily(text).unwrap().bars.len(), 1);
        let bad = read_as("AAPL", SegmentKind::Bars1m, None, text).unwrap_err();
        assert!(bad[0].reason.contains("longer than one minute"), "{bad:?}");
        // Another name of the listing is fine, another listing is not.
        let kind = SegmentKind::Bars1d;
        assert!(read_as("NASDAQ:AAPL", kind, None, text).is_ok());
        let bad = read_as("MSFT", kind, None, text).unwrap_err();
        assert!(
            bad[0].line == 2 && bad[0].reason.contains("AUTO:AAPL"),
            "{bad:?}"
        );
    }

    #[test]
    fn prices_in_a_small_unit_become_the_main_currency() {
        let text = format!("{HEAD}2026-01-05,126.7,126.7,126.7,126.7,5\n");
        for (unit, want) in [("GBp", dec!(1.267)), ("GBP", dec!(126.7))] {
            let read = read_as("VOD.L", SegmentKind::Bars1d, Some(unit), &text).unwrap();
            assert_eq!(read.bars[0].close.as_decimal(), want);
            assert!(read.bars[0].instrument.unit().is_some());
        }
    }
}
