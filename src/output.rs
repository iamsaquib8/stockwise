//! Machine-readable output for scripts: `--json` and `--csv`.
//!
//! A command builds its rows once — structs deriving `Serialize` with
//! snake_case fields, holding the same numbers the table shows — and then
//! picks a renderer with [`Format`]. Only data goes to stdout; errors still
//! go to stderr through `anyhow`, with a non-zero exit code.

use anyhow::Result;
use serde::Serialize;
use serde_json::Value;
use std::borrow::Cow;

/// How a command prints its result.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Format {
    /// Coloured tables and charts for people (the default).
    #[default]
    Table,
    /// Pretty-printed JSON on stdout.
    Json,
    /// RFC 4180 CSV with a header row on stdout.
    Csv,
}

impl Format {
    pub fn from_flags(json: bool, csv: bool) -> Self {
        if json {
            Format::Json
        } else if csv {
            Format::Csv
        } else {
            Format::Table
        }
    }

    pub fn is_table(self) -> bool {
        self == Format::Table
    }
}

/// Print `value` as pretty JSON on stdout.
pub fn print_json<T: Serialize + ?Sized>(value: &T) -> Result<()> {
    let value = with_percent_aliases(serde_json::to_value(value)?);
    // println! (not a writer) so `| head` exits quietly via the broken-pipe hook.
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}

/// `_percent` is the documented suffix for percentages, but many keys still
/// end in `_pct`. Every `x_pct` key gets an `x_percent` twin right after it
/// (unless one exists), so scripts can use the documented name while old
/// scripts keep working. The `_pct` names go in 1.0.
pub fn with_percent_aliases(value: serde_json::Value) -> serde_json::Value {
    use serde_json::{Map, Value};
    match value {
        Value::Object(map) => {
            let keys: std::collections::HashSet<String> = map.keys().cloned().collect();
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                let v = with_percent_aliases(v);
                let alias = k
                    .strip_suffix("_pct")
                    .map(|stem| format!("{stem}_percent"))
                    .filter(|a| !keys.contains(a));
                match alias {
                    Some(a) => {
                        out.insert(k, v.clone());
                        out.insert(a, v);
                    }
                    None => {
                        out.insert(k, v);
                    }
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(with_percent_aliases).collect()),
        other => other,
    }
}

/// A row type that can be written as CSV.
///
/// `COLUMNS` names the serialized fields to write, in order. Every column
/// must be a field of the row (checked by [`missing_columns`] in tests).
pub trait CsvRow: Serialize {
    const COLUMNS: &'static [&'static str];
}

/// First characters that make Excel, Google Sheets or LibreOffice read a
/// cell as a formula.
/// A leading line feed is included: some importers skip it and read what
/// follows.
const FORMULA_START: [char; 7] = ['=', '+', '-', '@', '\t', '\r', '\n'];

/// Quote a CSV field per RFC 4180: fields containing a comma, double quote,
/// CR or LF are wrapped in double quotes, with inner quotes doubled.
///
/// Text that a spreadsheet would run as a formula (it starts with `=`, `+`,
/// `-`, `@`, tab, CR or LF) gets a leading `'` first, so it shows as text: a
/// symbol from an imported file cannot become `=HYPERLINK(...)` in an export.
/// Numbers such as `-200.00` or `-5.20%` stay as they are, so totals still
/// add up.
pub fn csv_escape(field: &str) -> Cow<'_, str> {
    let field: Cow<'_, str> = if field.starts_with(FORMULA_START) && !is_number(field) {
        Cow::Owned(format!("'{field}"))
    } else {
        Cow::Borrowed(field)
    };
    if field.contains([',', '"', '\n', '\r']) {
        Cow::Owned(format!("\"{}\"", field.replace('"', "\"\"")))
    } else {
        field
    }
}

/// A plain number a spreadsheet reads as a value: an optional sign, digits
/// with an optional decimal point and exponent, and an optional trailing `%`.
/// `inf` and `NaN`, which Rust would parse, are text.
fn is_number(field: &str) -> bool {
    let body = field.strip_suffix('%').unwrap_or(field);
    body.bytes().any(|b| b.is_ascii_digit())
        && body
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.' | b'e' | b'E'))
        && body.parse::<f64>().is_ok()
}

/// One CSV record, newline-terminated.
pub fn csv_line<S: AsRef<str>>(fields: &[S]) -> String {
    let mut line = fields
        .iter()
        .map(|f| csv_escape(f.as_ref()))
        .collect::<Vec<_>>()
        .join(",");
    line.push('\n');
    line
}

/// Text of one JSON value as a CSV cell: null is empty, strings are
/// unquoted, numbers and booleans as JSON writes them.
pub fn csv_cell(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        // A rule action (`crate::action::Action`) prints with its invalidation
        // level, reasons and disclaimer so single-column CSV exports (`picks --csv`)
        // retain the required action context.
        Value::Object(m)
            if m.contains_key("kind") && m.get("label").is_some_and(Value::is_string) =>
        {
            let label = m["label"].as_str().unwrap_or_default();
            let level = m
                .get("invalidation_price")
                .and_then(Value::as_f64)
                .map(|p| format!(" (invalid below {p:.2})"))
                .unwrap_or_default();
            let reasons = m
                .get("reasons")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("; ")
                })
                .unwrap_or_default();
            let disclaimer = m
                .get("disclaimer")
                .and_then(Value::as_str)
                .unwrap_or_default();
            match (reasons.is_empty(), disclaimer.is_empty()) {
                (false, false) => format!("{label}{level} — {reasons} ({disclaimer})"),
                (false, true) => format!("{label}{level} — {reasons}"),
                (true, false) => format!("{label}{level} ({disclaimer})"),
                (true, true) => format!("{label}{level}"),
            }
        }
        other => other.to_string(),
    }
}

/// Header plus one record per row.
pub fn to_csv<R: CsvRow>(rows: &[R]) -> Result<String> {
    let mut out = csv_line(R::COLUMNS);
    for row in rows {
        let value = serde_json::to_value(row)?;
        let cells: Vec<String> = R::COLUMNS
            .iter()
            .map(|c| value.get(c).map(csv_cell).unwrap_or_default())
            .collect();
        out.push_str(&csv_line(&cells));
    }
    Ok(out)
}

pub fn print_csv<R: CsvRow>(rows: &[R]) -> Result<()> {
    print!("{}", to_csv(rows)?);
    Ok(())
}

/// Columns of `R` that `row` does not serialize, and serialized fields that
/// are not columns. Both empty means CSV and JSON carry the same fields.
#[cfg(test)]
pub fn missing_columns<R: CsvRow>(row: &R) -> (Vec<String>, Vec<String>) {
    let value = serde_json::to_value(row).expect("row serializes");
    let obj = value.as_object().expect("row serializes to an object");
    let missing = R::COLUMNS
        .iter()
        .filter(|c| !obj.contains_key(**c))
        .map(|c| c.to_string())
        .collect();
    let extra = obj
        .keys()
        .filter(|k| !R::COLUMNS.contains(&k.as_str()))
        .cloned()
        .collect();
    (missing, extra)
}

/// Round to `places` decimals so derived values (P&L, percentages) don't
/// print float noise such as `12.300000000000002` in JSON or CSV.
pub fn round(x: f64, places: i32) -> f64 {
    let f = 10f64.powi(places);
    (x * f).round() / f
}

pub fn round_opt(x: Option<f64>, places: i32) -> Option<f64> {
    x.map(|v| round(v, places))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pct_keys_get_percent_twins_in_place() {
        let v = with_percent_aliases(serde_json::json!({
            "symbol": "TCS",
            "weight_pct": 12.5,
            "pnl_percent": 3.0,
            "pnl_pct": 3.0,
            "rows": [{"share_pct": 40.0}],
        }));
        let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "symbol",
                "weight_pct",
                "weight_percent",
                "pnl_percent",
                "pnl_pct",
                "rows"
            ]
        );
        assert_eq!(v["rows"][0]["share_percent"], 40.0);
        assert_eq!(v["rows"][0]["share_pct"], 40.0);
    }

    #[derive(Serialize)]
    struct Row {
        symbol: String,
        price: Option<f64>,
        held: bool,
    }

    impl CsvRow for Row {
        const COLUMNS: &'static [&'static str] = &["symbol", "price", "held"];
    }

    #[test]
    fn plain_fields_are_not_quoted() {
        assert_eq!(csv_escape("TCS.NS"), "TCS.NS");
        assert_eq!(csv_escape(""), "");
        assert_eq!(csv_escape("-12.5"), "-12.5");
    }

    #[test]
    fn special_characters_are_quoted_per_rfc_4180() {
        assert_eq!(csv_escape("M&M, Ltd"), "\"M&M, Ltd\"");
        assert_eq!(csv_escape("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(csv_escape("two\nlines"), "\"two\nlines\"");
        assert_eq!(csv_escape("cr\rhere"), "\"cr\rhere\"");
        assert_eq!(csv_escape("\""), "\"\"\"\"");
    }

    #[test]
    fn spreadsheet_formulas_become_text() {
        assert_eq!(csv_escape("=1+1"), "'=1+1");
        assert_eq!(csv_escape("+SUM(A1:A9)"), "'+SUM(A1:A9)");
        assert_eq!(csv_escape("-2+3"), "'-2+3");
        assert_eq!(csv_escape("@SUM(A1)"), "'@SUM(A1)");
        assert_eq!(csv_escape("\t=1"), "'\t=1");
        // A leading line feed is neutralized, then quoted.
        assert_eq!(csv_escape("\n=1+1"), "\"'\n=1+1\"");
        // The prefix goes inside the RFC 4180 quotes.
        assert_eq!(csv_escape("\r=1"), "\"'\r=1\"");
        assert_eq!(
            csv_escape("=HYPERLINK(\"http://x\",\"y\")"),
            "\"'=HYPERLINK(\"\"http://x\"\",\"\"y\"\")\""
        );
        // Rust parses these as numbers; a spreadsheet does not.
        assert_eq!(csv_escape("-inf"), "'-inf");
        assert_eq!(csv_escape("+NaN"), "'+NaN");
        assert_eq!(csv_escape("-5%+A1"), "'-5%+A1");
    }

    #[test]
    fn numbers_and_plain_text_are_unchanged() {
        assert_eq!(csv_escape("-200.00"), "-200.00");
        assert_eq!(csv_escape("+5"), "+5");
        assert_eq!(csv_escape("-5.20%"), "-5.20%");
        assert_eq!(csv_escape("-1.5e-7"), "-1.5e-7");
        assert_eq!(csv_escape("RELIANCE.NS"), "RELIANCE.NS");
        assert_eq!(csv_escape("M&M.NS"), "M&M.NS");
        // Only the first character counts.
        assert_eq!(csv_escape("BAJAJ-AUTO.NS"), "BAJAJ-AUTO.NS");
        assert_eq!(csv_escape("1+1"), "1+1");
        assert_eq!(
            csv_line(&["=1", "-3.50", "TCS"]),
            "'=1,-3.50,TCS\n",
            "csv_line goes through csv_escape"
        );
    }

    #[test]
    fn csv_line_joins_and_terminates() {
        assert_eq!(csv_line(&["a", "b,c", ""]), "a,\"b,c\",\n");
    }

    #[test]
    fn rows_render_with_header_nulls_empty() {
        let rows = vec![
            Row {
                symbol: "TCS.NS".into(),
                price: Some(3512.4),
                held: true,
            },
            Row {
                symbol: "Odd, \"Co\"".into(),
                price: None,
                held: false,
            },
        ];
        assert_eq!(
            to_csv(&rows).unwrap(),
            "symbol,price,held\nTCS.NS,3512.4,true\n\"Odd, \"\"Co\"\"\",,false\n"
        );
        assert_eq!(to_csv::<Row>(&[]).unwrap(), "symbol,price,held\n");
    }

    #[test]
    fn missing_columns_reports_both_directions() {
        let row = Row {
            symbol: "X".into(),
            price: None,
            held: false,
        };
        assert_eq!(missing_columns(&row), (vec![], vec![]));
    }

    #[test]
    fn format_from_flags() {
        assert_eq!(Format::from_flags(false, false), Format::Table);
        assert_eq!(Format::from_flags(true, false), Format::Json);
        assert_eq!(Format::from_flags(false, true), Format::Csv);
    }

    #[test]
    fn rounding_removes_float_noise() {
        assert_eq!(round(0.1 + 0.2, 2), 0.3);
        assert_eq!(round(-12.346, 2), -12.35);
        assert_eq!(round_opt(None, 2), None);
    }
}
