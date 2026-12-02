//! The parsers behind `equity-comp import`: stock-plan exports from E*TRADE
//! (Morgan Stanley at Work), Schwab Equity Award Center, Fidelity
//! NetBenefits and Shareworks, and StockWise's own generic CSV. Tables in,
//! events out (grants, RSU vests, ESPP purchases, sales, scheduled vests), no
//! I/O.
//!
//! This file uses nothing else from the crate (only `std`, `anyhow`,
//! `chrono` and `serde`), so `fuzz/` can compile it on its own with
//! `#[path]` (it needs `serde` with `derive` and chrono's `serde` feature).
//! Keep `crate::` paths out of it (tests excepted).
//!
//! Numbers are exact: share counts, per-share prices, rates and percentages
//! are [`Dec`], a fixed-point decimal with six places, parsed from the text
//! of the cell (never through `f64`). A row that lacks a number the cost
//! basis depends on (the fair market value at vest or purchase) is rejected
//! with the reason, never imported with a zero.
//!
//! Which layouts are verified: the generic layout is StockWise's own
//! (documented in `docs/guide-equity-comp.md`). The broker layouts follow
//! column names from public documentation and open-source parsers of the
//! same exports; they are best effort, and a file without the expected
//! columns is refused with the names of the columns that are missing.

use anyhow::{Result, bail};
use chrono::NaiveDate;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

// ── Fixed-point numbers ──

/// Units of [`Dec`] per whole unit: six decimal places.
pub const SCALE: i64 = 1_000_000;

/// Largest magnitude accepted: 10¹² whole units (a share count, a price).
/// Products of two such numbers still fit in `i128`.
const MAX_UNITS: i128 = 1_000_000_000_000;

/// A decimal with six places, as an integer count of millionths: share
/// counts (fractional ESPP shares), per-share prices, exchange rates and
/// percentages. Stored as a string in JSON (`"123.4567"`), so it round-trips
/// exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Dec(pub i64);

/// `n / d` rounded half away from zero, if it fits in `i64`.
fn round_div(n: i128, d: i128) -> Option<i64> {
    if d == 0 {
        return None;
    }
    let q = n / d;
    let r = n % d;
    let q = if 2 * r.abs() >= d.abs() {
        q + n.signum() * d.signum()
    } else {
        q
    };
    i64::try_from(q).ok()
}

impl Dec {
    pub const ZERO: Dec = Dec(0);

    /// A whole number (tests and constants).
    pub fn units(n: i64) -> Dec {
        Dec(n.saturating_mul(SCALE))
    }

    /// The number in a cell: `1234.5678`, `$1,234.56`, `(12.50)`, `-3`,
    /// `15%`, `USD 12.30`, `1.5E-2`. More than six decimals round half away
    /// from zero. `None` for anything else (`--`, `N/A`, words, blanks).
    pub fn parse(raw: &str) -> Option<Dec> {
        let cleaned: String = raw
            .trim()
            .trim_matches('"')
            .chars()
            .filter(|c| !matches!(c, ',' | '$' | '₹' | '£' | '€' | '\u{a0}' | ' ' | '_'))
            .collect::<String>()
            .to_ascii_uppercase();
        let mut t = cleaned.as_str();
        for code in ["USD", "INR", "GBP", "EUR", "CAD"] {
            if let Some(rest) = t.strip_prefix(code) {
                t = rest;
                break;
            }
            if let Some(rest) = t.strip_suffix(code) {
                t = rest;
                break;
            }
        }
        let t = t.strip_suffix('%').unwrap_or(t);
        let (neg, body) = if let Some(inner) = t.strip_prefix('(').and_then(|x| x.strip_suffix(')'))
        {
            (true, inner)
        } else if let Some(rest) = t.strip_prefix('-') {
            (true, rest)
        } else {
            (false, t.strip_prefix('+').unwrap_or(t))
        };
        let (mantissa, exp) = match body.split_once('E') {
            Some((m, e)) => (m, e.parse::<i32>().ok().filter(|e| e.abs() <= 30)?),
            None => (body, 0),
        };
        let (int, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        if (int.is_empty() && frac.is_empty())
            || !int.bytes().all(|b| b.is_ascii_digit())
            || !frac.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let digits = format!("{int}{frac}");
        let digits = digits.trim_start_matches('0');
        if digits.len() > 36 {
            return None;
        }
        let n: i128 = if digits.is_empty() {
            0
        } else {
            digits.parse().ok()?
        };
        // n × 10^(exp − frac digits) units = n × 10^shift millionths.
        let shift = 6 + exp - frac.len() as i32;
        let micro: i128 = if shift >= 0 {
            n.checked_mul(10i128.checked_pow(shift as u32)?)?
        } else if -shift > 36 {
            0
        } else {
            i128::from(round_div(n, 10i128.pow((-shift) as u32))?)
        };
        if micro > MAX_UNITS * i128::from(SCALE) {
            return None;
        }
        let v = i64::try_from(micro).ok()?;
        Some(Dec(if neg { -v } else { v }))
    }

    pub fn is_zero(self) -> bool {
        self.0 == 0
    }

    pub fn is_positive(self) -> bool {
        self.0 > 0
    }

    pub fn checked_add(self, other: Dec) -> Option<Dec> {
        self.0.checked_add(other.0).map(Dec)
    }

    pub fn checked_sub(self, other: Dec) -> Option<Dec> {
        self.0.checked_sub(other.0).map(Dec)
    }

    /// `self × other`, rounded to six places.
    pub fn mul(self, other: Dec) -> Option<Dec> {
        round_div(i128::from(self.0) * i128::from(other.0), i128::from(SCALE)).map(Dec)
    }

    /// `self ÷ other`, rounded to six places; `None` for a zero divisor.
    pub fn div(self, other: Dec) -> Option<Dec> {
        round_div(i128::from(self.0) * i128::from(SCALE), i128::from(other.0)).map(Dec)
    }

    /// `self` shares at `price` each, in minor units (cents, paise),
    /// rounded half away from zero once, at the end.
    pub fn times_minor(self, price: Dec) -> Option<i64> {
        round_div(
            i128::from(self.0) * i128::from(price.0),
            i128::from(SCALE) * i128::from(SCALE) / 100,
        )
    }

    /// An amount (fees, a total) in minor units.
    pub fn to_minor(self) -> Option<i64> {
        round_div(i128::from(self.0), i128::from(SCALE / 100))
    }

    /// For display, charts and the portfolio file (which keeps `f64`).
    pub fn as_f64(self) -> f64 {
        self.0 as f64 / SCALE as f64
    }
}

impl fmt::Display for Dec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let abs = self.0.unsigned_abs();
        let scale = SCALE.unsigned_abs();
        let frac = format!("{:06}", abs % scale);
        let frac = frac.trim_end_matches('0');
        let sign = if self.0 < 0 { "-" } else { "" };
        if frac.is_empty() {
            write!(f, "{sign}{}", abs / scale)
        } else {
            write!(f, "{sign}{}.{frac}", abs / scale)
        }
    }
}

impl Serialize for Dec {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Dec {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Visit;
        impl serde::de::Visitor<'_> for Visit {
            type Value = Dec;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a decimal number")
            }
            fn visit_str<E: serde::de::Error>(self, s: &str) -> std::result::Result<Dec, E> {
                Dec::parse(s).ok_or_else(|| E::custom(format!("`{s}` is not a decimal number")))
            }
            fn visit_i64<E: serde::de::Error>(self, n: i64) -> std::result::Result<Dec, E> {
                self.visit_str(&n.to_string())
            }
            fn visit_u64<E: serde::de::Error>(self, n: u64) -> std::result::Result<Dec, E> {
                self.visit_str(&n.to_string())
            }
            fn visit_f64<E: serde::de::Error>(self, n: f64) -> std::result::Result<Dec, E> {
                self.visit_str(&n.to_string())
            }
        }
        d.deserialize_any(Visit)
    }
}

// ── Dates ──

/// A date as stock-plan exports write it: `2024-03-15`, `03/15/2024`,
/// `03/15/24`, `15-MAR-2024`, `Mar 15, 2024`, `2024/03/15`, a timestamp
/// (`2024-03-15 00:00:00`), or an Excel serial day (`45366`). US exports
/// put the month first, so `03/04/2024` is 4 March.
pub fn parse_date(raw: &str) -> Option<NaiveDate> {
    let t = raw.trim().trim_matches('"').trim();
    if t.is_empty() {
        return None;
    }
    let sane = |d: NaiveDate| {
        use chrono::Datelike;
        (1970..=2100).contains(&d.year()).then_some(d)
    };
    for f in ["%b %d, %Y", "%B %d, %Y", "%d %b %Y"] {
        if let Ok(d) = NaiveDate::parse_from_str(t, f) {
            return sane(d);
        }
    }
    let first = t.split([' ', 'T']).next().unwrap_or(t);
    let parts: Vec<&str> = first.split(['/', '-']).collect();
    let two_digit_year = parts.len() == 3 && parts[0].len() <= 2 && parts[2].len() == 2;
    let formats: &[&str] = if two_digit_year {
        &["%m/%d/%y", "%d-%b-%y", "%m-%d-%y"]
    } else {
        &[
            "%Y-%m-%d", "%m/%d/%Y", "%d-%b-%Y", "%Y/%m/%d", "%b-%d-%Y", "%m-%d-%Y",
        ]
    };
    for f in formats {
        if let Ok(d) = NaiveDate::parse_from_str(first, f) {
            return sane(d);
        }
    }
    // An Excel serial day (1899-12-30 is day 0), as a workbook stores dates.
    let serial = first.strip_suffix(".0").unwrap_or(first);
    if (4..=5).contains(&serial.len()) && serial.bytes().all(|b| b.is_ascii_digit()) {
        let n: i64 = serial.parse().ok()?;
        if (20_000..=80_000).contains(&n) {
            return NaiveDate::from_ymd_opt(1899, 12, 30)?
                .checked_add_signed(chrono::Duration::days(n))
                .and_then(sane);
        }
    }
    None
}

// ── Events ──

/// The kind of plan shares came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Plan {
    /// Restricted stock units (and restricted stock awards).
    Rsu,
    /// A US Sec. 423 employee stock purchase plan (or a foreign plan run
    /// the same way).
    Espp,
}

impl Plan {
    pub fn label(self) -> &'static str {
        match self {
            Plan::Rsu => "RSU",
            Plan::Espp => "ESPP",
        }
    }
}

fn usd() -> String {
    "USD".to_string()
}

fn is_usd(c: &str) -> bool {
    c == "USD"
}

/// An award: how many shares were granted (the schedule is separate).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Grant {
    pub symbol: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_id: Option<String>,
    pub plan: Plan,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<NaiveDate>,
    /// Shares granted in total.
    pub shares: Dec,
}

/// An RSU vest (release, lapse): `shares` vested at `fmv` each; `withheld`
/// of them were withheld or sold to cover tax and `net` were deposited.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Vest {
    pub symbol: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_id: Option<String>,
    pub date: NaiveDate,
    /// Gross shares vested.
    pub shares: Dec,
    /// Fair market value per share on the vest date: the income taxed at
    /// vest and the cost basis of every share of the vest.
    pub fmv: Dec,
    /// Shares withheld or sold for tax.
    pub withheld: Dec,
    /// Shares deposited in the account.
    pub net: Dec,
    /// The price the withheld shares were sold at (sell-to-cover). `None`:
    /// withheld by the employer (net settlement), not sold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_price: Option<Dec>,
    #[serde(default = "usd", skip_serializing_if = "is_usd")]
    pub currency: String,
    /// Rupees per unit of `currency` on the vest date, as the employer used
    /// it (payslip, Form 16): the perquisite and the cost in rupees.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inr_rate: Option<Dec>,
}

/// An ESPP purchase, with what Form 3922 reports for it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Purchase {
    pub symbol: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_id: Option<String>,
    /// The offering (grant, subscription) date: Form 3922 box 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offering_date: Option<NaiveDate>,
    /// The purchase (exercise) date: box 2.
    pub date: NaiveDate,
    /// Shares purchased: box 6.
    pub shares: Dec,
    /// Price paid per share: box 5.
    pub price: Dec,
    /// Fair market value per share on the purchase date: box 4.
    pub fmv: Dec,
    /// Fair market value per share on the offering date: box 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offering_fmv: Option<Dec>,
    /// The plan's discount in percent (15 for 15%).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discount_pct: Option<Dec>,
    /// Price per share as if the option had been exercised on the offering
    /// date: box 8.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_price: Option<Dec>,
    /// Shares withheld or sold for tax at purchase (outside the US).
    #[serde(default)]
    pub withheld: Dec,
    /// Shares deposited.
    pub net: Dec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_price: Option<Dec>,
    #[serde(default = "usd", skip_serializing_if = "is_usd")]
    pub currency: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inr_rate: Option<Dec>,
}

/// A sale of plan shares, with what the export says about the lot sold.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sale {
    pub symbol: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<Plan>,
    pub date: NaiveDate,
    pub shares: Dec,
    /// Gross proceeds per share.
    pub price: Dec,
    /// Commissions and fees, in total.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fees: Option<Dec>,
    /// The vest or purchase date of the shares sold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acquired: Option<NaiveDate>,
    /// Cost basis per share as the broker reports it (Form 1099-B).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_basis: Option<Dec>,
    /// Sold at vest or purchase to cover the tax.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sell_to_cover: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vest_fmv: Option<Dec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purchase_price: Option<Dec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purchase_fmv: Option<Dec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offering_date: Option<NaiveDate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offering_fmv: Option<Dec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discount_pct: Option<Dec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_price: Option<Dec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_id: Option<String>,
    #[serde(default = "usd", skip_serializing_if = "is_usd")]
    pub currency: String,
    /// Rupees per unit of `currency` on the sale date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inr_rate: Option<Dec>,
}

/// A vest still to come.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Scheduled {
    pub symbol: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_id: Option<String>,
    pub date: NaiveDate,
    pub shares: Dec,
}

/// One thing an export records.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Grant(Grant),
    Vest(Vest),
    Purchase(Purchase),
    Sale(Sale),
    Scheduled(Scheduled),
}

impl Event {
    pub fn symbol(&self) -> &str {
        match self {
            Event::Grant(g) => &g.symbol,
            Event::Vest(v) => &v.symbol,
            Event::Purchase(p) => &p.symbol,
            Event::Sale(s) => &s.symbol,
            Event::Scheduled(s) => &s.symbol,
        }
    }
}

/// A row that was not imported, and why.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Rejected {
    /// The sheet (an .xlsx tab), empty for a CSV file.
    pub sheet: String,
    /// 1-based row number in the sheet or file.
    pub line: usize,
    pub what: String,
    pub why: String,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Parsed {
    pub events: Vec<Event>,
    pub rejected: Vec<Rejected>,
    /// What was read, and anything left aside on purpose.
    pub notes: Vec<String>,
}

/// A sheet of cells: one CSV file, or one tab of a workbook.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Table {
    pub name: String,
    pub rows: Vec<Vec<String>>,
}

/// Split CSV text into rows (RFC 4180: quoted fields, `""` for a quote,
/// line breaks inside quotes). A byte-order mark is dropped.
pub fn csv_table(name: &str, text: &str) -> Table {
    let text = text.trim_start_matches('\u{feff}');
    let mut rows = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                field.push('"');
                chars.next();
            }
            '"' => quoted = !quoted,
            ',' if !quoted => row.push(std::mem::take(&mut field)),
            '\r' if !quoted => {}
            '\n' if !quoted => {
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
            }
            _ => field.push(c),
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    Table {
        name: name.to_string(),
        rows,
    }
}

// ── Formats ──

/// The export a file comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// StockWise's documented CSV layout.
    Generic,
    /// E*TRADE from Morgan Stanley (Morgan Stanley at Work): Benefit
    /// History (ESPP and Restricted Stock tabs) and Gains & Losses.
    Etrade,
    /// Schwab Equity Award Center transaction history (CSV).
    Schwab,
    /// Fidelity NetBenefits stock plan transaction history.
    Fidelity,
    /// Morgan Stanley Shareworks reports: releases, ESPP purchases, sales.
    Shareworks,
}

impl Format {
    /// The `--format` value, also the default account name.
    pub fn name(self) -> &'static str {
        match self {
            Format::Generic => "generic",
            Format::Etrade => "etrade",
            Format::Schwab => "schwab",
            Format::Fidelity => "fidelity",
            Format::Shareworks => "shareworks",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Format::Generic => "StockWise generic CSV",
            Format::Etrade => "E*TRADE (Morgan Stanley at Work)",
            Format::Schwab => "Schwab Equity Award Center",
            Format::Fidelity => "Fidelity NetBenefits",
            Format::Shareworks => "Shareworks (Morgan Stanley)",
        }
    }

    /// Whether the layout is StockWise's own (verified) or follows a
    /// broker's export as documented elsewhere (best effort).
    pub fn verified(self) -> bool {
        self == Format::Generic
    }

    fn layouts(self) -> &'static [Layout] {
        match self {
            Format::Generic => &[GENERIC],
            Format::Fidelity => &[FIDELITY],
            Format::Etrade => &[ETRADE_GAINS, ETRADE_ESPP, ETRADE_RSU],
            Format::Schwab => &[SCHWAB],
            Format::Shareworks => &[SW_RELEASES, SW_PURCHASES, SW_SALES],
        }
    }
}

/// The column names (any one of them) a layout needs, and how it reads
/// the rows under its header.
struct Layout {
    name: &'static str,
    required: &'static [&'static [&'static str]],
    read: fn(&mut Reader, &Header, usize),
}

/// Lowercase letters and digits only: `Purchased Qty.` → `purchasedqty`.
fn norm(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// A header row: each column's names, normalised (a column can have two,
/// when a sub-header row names it more precisely).
struct Header {
    cols: Vec<Vec<String>>,
}

impl Header {
    fn new(row: &[String], sub: Option<&[String]>) -> Self {
        let width = row.len().max(sub.map_or(0, <[String]>::len));
        let cols = (0..width)
            .map(|i| {
                let top = row.get(i).map(|s| norm(s)).unwrap_or_default();
                let below = sub
                    .and_then(|s| s.get(i))
                    .map(|s| norm(s))
                    .unwrap_or_default();
                let mut names = Vec::new();
                match (top.is_empty(), below.is_empty()) {
                    (false, true) => names.push(top),
                    (true, false) => names.push(below),
                    (false, false) => {
                        names.push(format!("{top}{below}"));
                        names.push(below);
                        names.push(top);
                    }
                    (true, true) => {}
                }
                names
            })
            .collect();
        Header { cols }
    }

    /// Every column named by one of `aliases`, in the aliases' order.
    fn positions(&self, aliases: &[&str]) -> Vec<usize> {
        let mut out = Vec::new();
        for a in aliases {
            let a = norm(a);
            for (i, names) in self.cols.iter().enumerate() {
                if names.contains(&a) && !out.contains(&i) {
                    out.push(i);
                }
            }
        }
        out
    }

    fn has(&self, aliases: &[&str]) -> bool {
        !self.positions(aliases).is_empty()
    }
}

/// Whether a row reads as a sub-header: some text, no number or date.
fn looks_like_subheader(row: &[String]) -> bool {
    let filled: Vec<&String> = row.iter().filter(|c| !blank(c)).collect();
    !filled.is_empty()
        && filled
            .iter()
            .all(|c| Dec::parse(c).is_none() && parse_date(c).is_none())
}

/// The header row of `table` for `layout`: the first of the first 40 rows
/// that has all its columns. Otherwise the columns missing from the row that
/// came closest.
fn find_header(
    table: &Table,
    layout: &Layout,
) -> std::result::Result<(usize, Header), Vec<String>> {
    let mut best: Option<Vec<String>> = None;
    for (i, row) in table.rows.iter().take(40).enumerate() {
        let sub = table
            .rows
            .get(i + 1)
            .filter(|r| looks_like_subheader(r))
            .map(Vec::as_slice);
        let header = Header::new(row, sub);
        let missing: Vec<String> = layout
            .required
            .iter()
            .filter(|names| !header.has(names))
            .map(|names| names[0].to_string())
            .collect();
        if missing.is_empty() {
            let skip = usize::from(sub.is_some());
            return Ok((i + skip, header));
        }
        if best.as_ref().is_none_or(|b| missing.len() < b.len()) {
            best = Some(missing);
        }
    }
    Err(best.unwrap_or_else(|| {
        layout
            .required
            .iter()
            .map(|names| names[0].to_string())
            .collect()
    }))
}

/// Read `tables` as `format`. Each table is matched against the format's
/// layouts by its header; a file none of them matches is an error naming
/// the missing columns.
pub fn parse(format: Format, tables: &[Table], opts: &Options) -> Result<Parsed> {
    let mut out = Parsed::default();
    let mut matched = 0;
    let mut misses: Vec<String> = Vec::new();
    for table in tables {
        if table.rows.iter().all(|r| r.iter().all(|c| blank(c))) {
            continue;
        }
        let mut found = false;
        let mut table_misses = Vec::new();
        for layout in format.layouts() {
            match find_header(table, layout) {
                Ok((h, header)) => {
                    let mut reader = Reader {
                        table,
                        out: &mut out,
                        today: opts.today,
                        symbol: opts.symbol.as_deref(),
                    };
                    (layout.read)(&mut reader, &header, h);
                    found = true;
                    break;
                }
                Err(missing) => table_misses.push(format!(
                    "{} needs {} (missing)",
                    layout.name,
                    missing.join(", ")
                )),
            }
        }
        if found {
            matched += 1;
        } else if !table.name.is_empty() {
            out.notes.push(format!(
                "Sheet \"{}\" skipped: no {} columns.",
                table.name,
                format.label()
            ));
            misses.extend(table_misses);
        } else {
            misses.extend(table_misses);
        }
    }
    if matched == 0 {
        misses.dedup();
        bail!(
            "Could not read this file as {}. {}. Check --format, or use --format generic (see `stockwise equity-comp import --help`).",
            format.label(),
            if misses.is_empty() {
                "The file is empty".to_string()
            } else {
                misses.join("; ")
            }
        );
    }
    if !format.verified() {
        out.notes.push(format!(
            "{} layouts are read best effort from public descriptions of the export: check the imported figures against your statements.",
            format.label()
        ));
    }
    Ok(out)
}

// ── Reading rows ──

fn blank(s: &str) -> bool {
    let t = s.trim().trim_matches('"').trim();
    t.is_empty() || matches!(t, "-" | "--" | "—") || t.eq_ignore_ascii_case("n/a")
}

/// One data row, looked up by column name.
struct Rec<'a> {
    cells: &'a [String],
    header: &'a Header,
}

impl Rec<'_> {
    /// The first non-blank cell among the columns `aliases` name.
    fn text(&self, aliases: &[&str]) -> Option<String> {
        self.header
            .positions(aliases)
            .into_iter()
            .filter_map(|i| self.cells.get(i))
            .find(|c| !blank(c))
            .map(|c| c.trim().trim_matches('"').trim().to_string())
    }

    /// A number: `Ok(None)` when blank, `Err` when the cell is not one.
    fn dec(&self, aliases: &[&str]) -> std::result::Result<Option<Dec>, String> {
        match self.text(aliases) {
            None => Ok(None),
            Some(t) => Dec::parse(&t)
                .map(Some)
                .ok_or_else(|| format!("`{t}` in {} is not a number", aliases[0])),
        }
    }

    fn date(&self, aliases: &[&str]) -> std::result::Result<Option<NaiveDate>, String> {
        match self.text(aliases) {
            None => Ok(None),
            Some(t) => parse_date(&t)
                .map(Some)
                .ok_or_else(|| format!("`{t}` in {} is not a date", aliases[0])),
        }
    }

    fn need_dec(&self, aliases: &[&str]) -> std::result::Result<Dec, String> {
        self.dec(aliases)?
            .ok_or_else(|| format!("no {}", aliases[0]))
    }

    fn need_date(&self, aliases: &[&str]) -> std::result::Result<NaiveDate, String> {
        self.date(aliases)?
            .ok_or_else(|| format!("no {}", aliases[0]))
    }

    fn is_blank(&self) -> bool {
        self.cells.iter().all(|c| blank(c))
    }

    /// The row's first few cells, to name it in a message.
    fn label(&self) -> String {
        let cells: Vec<&str> = self
            .cells
            .iter()
            .map(|c| c.trim())
            .filter(|c| !c.is_empty())
            .take(4)
            .collect();
        cells.join(" · ")
    }
}

/// What a file is read with besides its own columns.
#[derive(Debug, Clone, PartialEq)]
pub struct Options {
    /// Rows dated after this day with no fair market value are vests still
    /// to come.
    pub today: NaiveDate,
    /// The ticker for rows of a file with no symbol column (Shareworks
    /// reports name the company only in their title).
    pub symbol: Option<String>,
}

struct Reader<'a> {
    table: &'a Table,
    out: &'a mut Parsed,
    today: NaiveDate,
    symbol: Option<&'a str>,
}

impl<'a> Reader<'a> {
    fn reject(&mut self, line: usize, what: impl Into<String>, why: impl Into<String>) {
        self.out.rejected.push(Rejected {
            sheet: self.table.name.clone(),
            line,
            what: what.into(),
            why: why.into(),
        });
    }

    /// The data rows under the header at `h`, with their 1-based line.
    fn rows<'h>(&self, header: &'h Header, h: usize) -> Vec<(usize, Rec<'h>)>
    where
        'a: 'h,
    {
        let table: &'a Table = self.table;
        table
            .rows
            .iter()
            .enumerate()
            .skip(h + 1)
            .map(|(i, cells)| (i + 1, Rec { cells, header }))
            .filter(|(_, r)| !r.is_blank())
            .collect()
    }

    /// Add `event` after checking its numbers; a bad one is rejected.
    fn push(&mut self, line: usize, what: String, event: std::result::Result<Event, String>) {
        match event.and_then(|e| check(&e).map(|()| e)) {
            Ok(e) => self.out.events.push(e),
            Err(why) => self.reject(line, what, why),
        }
    }

    /// The row's symbol, else the one given for the file (`--symbol`).
    fn symbol(&self, rec: &Rec, aliases: &[&str]) -> std::result::Result<String, String> {
        symbol_of(rec, aliases).or_else(|e| {
            self.symbol
                .map(str::to_uppercase)
                .filter(|s| !s.is_empty())
                .ok_or(e)
        })
    }
}

/// The checks every event must pass, whatever file it came from.
fn check(event: &Event) -> std::result::Result<(), String> {
    let positive = |d: Dec, what: &str| {
        if d.is_positive() {
            Ok(())
        } else {
            Err(format!("{what} must be above zero"))
        }
    };
    let not_negative = |d: Option<Dec>, what: &str| match d {
        Some(d) if d.0 < 0 => Err(format!("{what} can't be negative")),
        _ => Ok(()),
    };
    match event {
        Event::Grant(g) => positive(g.shares, "shares granted"),
        Event::Scheduled(s) => positive(s.shares, "shares to vest"),
        Event::Vest(v) => {
            positive(v.shares, "shares vested")?;
            positive(v.fmv, "the fair market value at vest")?;
            not_negative(Some(v.withheld), "shares withheld")?;
            not_negative(Some(v.net), "net shares")?;
            not_negative(v.cover_price, "the sell-to-cover price")?;
            if v.withheld.checked_add(v.net).is_none_or(|t| t > v.shares) {
                return Err(format!(
                    "{} withheld plus {} deposited is more than the {} vested",
                    v.withheld, v.net, v.shares
                ));
            }
            Ok(())
        }
        Event::Purchase(p) => {
            positive(p.shares, "shares purchased")?;
            positive(p.fmv, "the fair market value at purchase")?;
            positive(p.price, "the purchase price")?;
            not_negative(p.offering_fmv, "the offering-date value")?;
            not_negative(p.grant_price, "the offering-date price")?;
            not_negative(Some(p.withheld), "shares withheld")?;
            match p.discount_pct {
                Some(d) if d.0 < 0 || d > Dec::units(100) => {
                    return Err(format!("a discount of {d}% is not a percentage"));
                }
                _ => {}
            }
            if p.withheld.checked_add(p.net).is_none_or(|t| t > p.shares) {
                return Err(format!(
                    "{} withheld plus {} deposited is more than the {} purchased",
                    p.withheld, p.net, p.shares
                ));
            }
            Ok(())
        }
        Event::Sale(s) => {
            positive(s.shares, "shares sold")?;
            not_negative(Some(s.price), "the sale price")?;
            not_negative(s.fees, "fees")?;
            not_negative(s.reported_basis, "the reported basis")?;
            if let (Some(a), d) = (s.acquired, s.date)
                && a > d
            {
                return Err(format!("acquired on {a}, after the sale on {d}"));
            }
            Ok(())
        }
    }
}

/// `withheld` and `net` from what the row has: both, one (the other is
/// the rest of `shares`), or neither (nothing withheld).
fn split_shares(
    shares: Dec,
    withheld: Option<Dec>,
    net: Option<Dec>,
) -> std::result::Result<(Dec, Dec), String> {
    let rest = |part: Dec| {
        shares
            .checked_sub(part)
            .filter(|r| r.0 >= 0)
            .ok_or_else(|| format!("{part} is more than the {shares} shares"))
    };
    match (withheld, net) {
        (Some(w), Some(n)) => Ok((w, n)),
        (Some(w), None) => Ok((w, rest(w)?)),
        (None, Some(n)) => Ok((rest(n)?, n)),
        (None, None) => Ok((Dec::ZERO, shares)),
    }
}

fn symbol_of(rec: &Rec, aliases: &[&str]) -> std::result::Result<String, String> {
    rec.text(aliases)
        .map(|s| s.to_uppercase())
        .filter(|s| !s.is_empty() && s.len() <= 20 && !s.contains(char::is_whitespace))
        .ok_or_else(|| "no symbol".to_string())
}

fn currency_of(rec: &Rec, aliases: &[&str]) -> String {
    rec.text(aliases)
        .map(|c| c.to_uppercase())
        .filter(|c| c.len() == 3 && c.chars().all(|ch| ch.is_ascii_alphabetic()))
        .unwrap_or_else(usd)
}

fn yes(text: Option<String>) -> bool {
    text.is_some_and(|t| {
        let t = t.to_lowercase();
        matches!(t.as_str(), "yes" | "y" | "true" | "1") || t.contains("cover")
    })
}

// ── Generic and Fidelity: one row per event ──

/// Column names of a one-row-per-event layout.
struct Columns {
    kind: &'static [&'static str],
    symbol: &'static [&'static str],
    date: &'static [&'static str],
    shares: &'static [&'static str],
    fmv: &'static [&'static str],
    withheld: &'static [&'static str],
    net: &'static [&'static str],
    cover_price: &'static [&'static str],
    price: &'static [&'static str],
    purchase_price: &'static [&'static str],
    offering_date: &'static [&'static str],
    offering_fmv: &'static [&'static str],
    discount: &'static [&'static str],
    grant_price: &'static [&'static str],
    acquired: &'static [&'static str],
    plan: &'static [&'static str],
    fees: &'static [&'static str],
    reported_basis: &'static [&'static str],
    sell_to_cover: &'static [&'static str],
    grant_id: &'static [&'static str],
    currency: &'static [&'static str],
    inr_rate: &'static [&'static str],
}

const GENERIC_COLUMNS: Columns = Columns {
    kind: &["type"],
    symbol: &["symbol"],
    date: &["date"],
    shares: &["shares"],
    fmv: &["fmv"],
    withheld: &["withheld"],
    net: &["net_shares"],
    cover_price: &["cover_price"],
    price: &["price"],
    purchase_price: &["purchase_price"],
    offering_date: &["offering_date"],
    offering_fmv: &["offering_fmv"],
    discount: &["discount_pct"],
    grant_price: &["grant_price"],
    acquired: &["acquired"],
    plan: &["plan"],
    fees: &["fees"],
    reported_basis: &["reported_basis"],
    sell_to_cover: &["sell_to_cover"],
    grant_id: &["grant_id"],
    currency: &["currency"],
    inr_rate: &["inr_rate"],
};

const GENERIC: Layout = Layout {
    name: "the generic layout",
    required: &[&["type"], &["symbol"], &["date"], &["shares"]],
    read: read_generic,
};

fn read_generic(r: &mut Reader, header: &Header, at: usize) {
    read_rows(r, header, at, &GENERIC_COLUMNS);
}

/// Fidelity NetBenefits → Stock Plans → Transaction History, downloaded.
/// Not verified against a real file: names a NetBenefits export is likely
/// to use, plus the generic ones.
const FIDELITY_COLUMNS: Columns = Columns {
    kind: &[
        "transaction type",
        "transaction",
        "activity",
        "action",
        "type",
    ],
    symbol: &["symbol", "ticker", "stock symbol"],
    date: &["transaction date", "date", "vest date", "release date"],
    shares: &[
        "shares released",
        "gross shares",
        "shares vested",
        "shares purchased",
        "shares sold",
        "shares",
        "quantity",
    ],
    fmv: &[
        "fair market value",
        "fmv",
        "fmv per share",
        "market value per share",
        "release price",
        "vest price",
        "purchase date fmv",
        "fmv at purchase",
    ],
    withheld: &[
        "shares withheld",
        "shares withheld for taxes",
        "shares sold for taxes",
        "shares sold to cover",
        "withheld",
    ],
    net: &[
        "net shares",
        "net shares released",
        "shares deposited",
        "net_shares",
    ],
    cover_price: &["sell to cover price", "cover_price"],
    price: &["sale price", "price per share", "price"],
    purchase_price: &["purchase price", "purchase_price"],
    offering_date: &[
        "offering date",
        "offering start date",
        "grant date",
        "offering_date",
    ],
    offering_fmv: &[
        "offering date fmv",
        "fmv at offering",
        "grant date fmv",
        "offering_fmv",
    ],
    discount: &["discount percent", "discount", "discount_pct"],
    grant_price: &["grant_price"],
    acquired: &["date acquired", "acquisition date", "acquired"],
    plan: &["plan type", "plan", "award type"],
    fees: &["fees", "commission", "commissions and fees"],
    reported_basis: &["cost basis per share", "reported_basis"],
    sell_to_cover: &["sell to cover", "sell_to_cover", "order type"],
    grant_id: &["grant id", "grant number", "award id", "grant_id"],
    currency: &["currency"],
    inr_rate: &["inr_rate"],
};

const FIDELITY: Layout = Layout {
    name: "Fidelity NetBenefits transaction history",
    required: &[
        FIDELITY_COLUMNS.kind,
        FIDELITY_COLUMNS.symbol,
        FIDELITY_COLUMNS.date,
        FIDELITY_COLUMNS.shares,
    ],
    read: read_fidelity,
};

fn read_fidelity(r: &mut Reader, header: &Header, at: usize) {
    read_rows(r, header, at, &FIDELITY_COLUMNS);
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum RowKind {
    Grant,
    Vest,
    Espp,
    Sale { cover: bool },
    Scheduled,
}

/// What a type cell says: `vest`, `RSU Release`, `ESPP Purchase`, `Sell to
/// cover`, `Sale`, `Grant`, `Scheduled` and the like.
fn row_kind(text: &str) -> Option<RowKind> {
    let t = text.to_lowercase();
    let has = |w: &str| t.contains(w);
    if has("cover") {
        Some(RowKind::Sale { cover: true })
    } else if has("sale") || has("sell") || has("sold") {
        Some(RowKind::Sale { cover: false })
    } else if has("schedul") || has("unvested") || has("upcoming") {
        Some(RowKind::Scheduled)
    } else if has("espp") || has("purchase") {
        Some(RowKind::Espp)
    } else if has("vest") || has("release") || has("lapse") || has("rsu") || has("deposit") {
        Some(RowKind::Vest)
    } else if has("grant") || has("award") {
        Some(RowKind::Grant)
    } else {
        None
    }
}

fn plan_of(text: Option<String>) -> Option<Plan> {
    let t = text?.to_lowercase();
    if t.contains("espp") || t.contains("purchase") {
        Some(Plan::Espp)
    } else if t.contains("rsu") || t.contains("rs") || t.contains("restricted") {
        Some(Plan::Rsu)
    } else {
        None
    }
}

fn read_rows(r: &mut Reader, header: &Header, at: usize, c: &Columns) {
    let today = r.today;
    for (line, rec) in r.rows(header, at) {
        let label = rec.label();
        let Some(kind_text) = rec.text(c.kind) else {
            r.reject(line, label, "no type");
            continue;
        };
        let Some(kind) = row_kind(&kind_text) else {
            r.reject(
                line,
                label,
                format!("unknown type `{kind_text}` (use grant, vest, espp, sale or scheduled)"),
            );
            continue;
        };
        let event = (|| -> std::result::Result<Event, String> {
            let symbol = r.symbol(&rec, c.symbol)?;
            let date = rec.need_date(c.date)?;
            let shares = rec.need_dec(c.shares)?;
            let grant_id = rec.text(c.grant_id);
            let currency = currency_of(&rec, c.currency);
            let inr_rate = rec.dec(c.inr_rate)?;
            let fmv = rec.dec(c.fmv)?;
            Ok(match kind {
                RowKind::Grant => Event::Grant(Grant {
                    symbol,
                    grant_id,
                    plan: plan_of(rec.text(c.plan)).unwrap_or(Plan::Rsu),
                    date: Some(date),
                    shares,
                }),
                RowKind::Scheduled => Event::Scheduled(Scheduled {
                    symbol,
                    grant_id,
                    date,
                    shares,
                }),
                // A vest in the future without a value is still to come.
                RowKind::Vest if date > today && fmv.is_none() => Event::Scheduled(Scheduled {
                    symbol,
                    grant_id,
                    date,
                    shares,
                }),
                RowKind::Vest => {
                    let fmv = fmv.ok_or("no fair market value at vest (the cost basis): not imported with a zero basis")?;
                    let (withheld, net) =
                        split_shares(shares, rec.dec(c.withheld)?, rec.dec(c.net)?)?;
                    Event::Vest(Vest {
                        symbol,
                        grant_id,
                        date,
                        shares,
                        fmv,
                        withheld,
                        net,
                        cover_price: rec.dec(c.cover_price)?,
                        currency,
                        inr_rate,
                    })
                }
                RowKind::Espp => {
                    let fmv = fmv.ok_or("no fair market value at purchase (the cost basis)")?;
                    let price = match rec.dec(c.purchase_price)? {
                        Some(p) => p,
                        None => rec
                            .need_dec(c.price)
                            .map_err(|_| "no purchase price".to_string())?,
                    };
                    let (withheld, net) =
                        split_shares(shares, rec.dec(c.withheld)?, rec.dec(c.net)?)?;
                    Event::Purchase(Purchase {
                        symbol,
                        grant_id,
                        offering_date: rec.date(c.offering_date)?,
                        date,
                        shares,
                        price,
                        fmv,
                        offering_fmv: rec.dec(c.offering_fmv)?,
                        discount_pct: rec.dec(c.discount)?,
                        grant_price: rec.dec(c.grant_price)?,
                        withheld,
                        net,
                        cover_price: rec.dec(c.cover_price)?,
                        currency,
                        inr_rate,
                    })
                }
                RowKind::Sale { cover } => {
                    let plan = plan_of(rec.text(c.plan));
                    let purchase_price = rec.dec(c.purchase_price)?;
                    let plan = plan.or(purchase_price.map(|_| Plan::Espp));
                    let (vest_fmv, purchase_fmv) = match plan {
                        Some(Plan::Espp) => (None, fmv),
                        _ => (fmv, None),
                    };
                    Event::Sale(Sale {
                        symbol,
                        plan,
                        date,
                        shares,
                        price: rec
                            .need_dec(c.price)
                            .map_err(|_| "no sale price".to_string())?,
                        fees: rec.dec(c.fees)?,
                        acquired: rec.date(c.acquired)?,
                        reported_basis: rec.dec(c.reported_basis)?,
                        sell_to_cover: cover || yes(rec.text(c.sell_to_cover)),
                        vest_fmv,
                        purchase_price,
                        purchase_fmv,
                        offering_date: rec.date(c.offering_date)?,
                        offering_fmv: rec.dec(c.offering_fmv)?,
                        discount_pct: rec.dec(c.discount)?,
                        grant_price: rec.dec(c.grant_price)?,
                        grant_id,
                        currency,
                        inr_rate,
                    })
                }
            })
        })();
        r.push(line, label, event);
    }
}

// ── E*TRADE (Morgan Stanley at Work) ──

/// At Work → My Account → Gains & Losses → Download Expanded: one row per
/// lot sold (`Record Type` = `Sell`).
const ETRADE_GAINS: Layout = Layout {
    name: "E*TRADE Gains & Losses",
    required: &[
        &["Record Type"],
        &["Symbol"],
        &["Plan Type"],
        &["Quantity", "Qty."],
        &["Date Sold"],
        &["Proceeds Per Share"],
    ],
    read: read_etrade_gains,
};

fn read_etrade_gains(r: &mut Reader, header: &Header, at: usize) {
    for (line, rec) in r.rows(header, at) {
        let record = rec.text(&["Record Type"]).unwrap_or_default();
        if !record.eq_ignore_ascii_case("sell") {
            continue; // Summary and totals rows
        }
        let label = rec.label();
        let plan_text = rec.text(&["Plan Type"]).unwrap_or_default();
        let plan = match plan_text.to_uppercase().as_str() {
            "ESPP" => Plan::Espp,
            "RS" | "RSU" | "RSA" | "PSU" => Plan::Rsu,
            other => {
                r.reject(
                    line,
                    label,
                    format!("plan type `{other}` (stock options) is not supported"),
                );
                continue;
            }
        };
        let event = (|| -> std::result::Result<Event, String> {
            let symbol = r.symbol(&rec, &["Symbol"])?;
            let acquired = rec.date(&["Date Acquired", "Vest Date", "Purchase Date"])?;
            let adjusted = rec.dec(&["Adjusted Cost Basis Per Share"])?;
            let (vest_fmv, purchase_fmv, purchase_price) = match plan {
                Plan::Rsu => (rec.dec(&["Vest Date FMV"])?.or(adjusted), None, None),
                Plan::Espp => (
                    None,
                    rec.dec(&["Purchase Date Fair Mkt. Value", "Purchase Date FMV"])?,
                    rec.dec(&["Purchase Price"])?
                        .or(rec.dec(&["Acquisition Cost Per Share"])?),
                ),
            };
            Ok(Event::Sale(Sale {
                symbol,
                plan: Some(plan),
                date: rec.need_date(&["Date Sold"])?,
                shares: rec.need_dec(&["Quantity", "Qty."])?,
                price: rec.need_dec(&["Proceeds Per Share"])?,
                fees: None,
                acquired,
                reported_basis: rec.dec(&["Acquisition Cost Per Share"])?,
                sell_to_cover: yes(rec.text(&["Order Type"])),
                vest_fmv,
                purchase_price,
                purchase_fmv,
                offering_date: match plan {
                    Plan::Espp => rec.date(&["Grant Date"])?,
                    Plan::Rsu => None,
                },
                offering_fmv: match plan {
                    Plan::Espp => rec.dec(&["Grant Date FMV"])?,
                    Plan::Rsu => None,
                },
                discount_pct: rec.dec(&["Discount Percent"])?,
                grant_price: None,
                grant_id: rec.text(&["Grant Number"]),
                currency: usd(),
                inr_rate: None,
            }))
        })();
        r.push(line, label, event);
    }
}

/// Benefit History, ESPP tab: one `Purchase` row per purchase.
const ETRADE_ESPP: Layout = Layout {
    name: "E*TRADE Benefit History (ESPP)",
    required: &[
        &["Record Type"],
        &["Symbol"],
        &["Purchase Date"],
        &["Purchase Price"],
        &["Purchased Qty."],
        &["Purchase Date FMV"],
    ],
    read: read_etrade_espp,
};

fn read_etrade_espp(r: &mut Reader, header: &Header, at: usize) {
    for (line, rec) in r.rows(header, at) {
        let record = rec.text(&["Record Type"]).unwrap_or_default();
        if !record.eq_ignore_ascii_case("purchase") {
            continue; // Event rows repeat the purchase
        }
        let label = rec.label();
        let event = (|| -> std::result::Result<Event, String> {
            let shares = rec.need_dec(&["Purchased Qty."])?;
            let (withheld, net) = split_shares(
                shares,
                rec.dec(&["Tax Collection Shares"])?,
                rec.dec(&["Net Shares"])?,
            )?;
            Ok(Event::Purchase(Purchase {
                symbol: r.symbol(&rec, &["Symbol"])?,
                grant_id: rec.text(&["Grant Number"]),
                offering_date: rec.date(&["Grant Date", "Offering Date"])?,
                date: rec.need_date(&["Purchase Date"])?,
                shares,
                price: rec.need_dec(&["Purchase Price"])?,
                fmv: rec
                    .dec(&["Purchase Date FMV"])?
                    .ok_or("no Purchase Date FMV (the cost basis)")?,
                offering_fmv: rec.dec(&["Grant Date FMV"])?,
                discount_pct: rec.dec(&["Discount Percent"])?,
                grant_price: None,
                withheld,
                net,
                cover_price: None,
                currency: usd(),
                inr_rate: None,
            }))
        })();
        r.push(line, label, event);
    }
}

/// Benefit History, Restricted Stock tab: `Grant` rows, then per grant
/// `Event` rows (`Shares released`), `Vest Schedule` rows and `Tax
/// Withholding` rows (the taxable gain, which is the value at vest).
const ETRADE_RSU: Layout = Layout {
    name: "E*TRADE Benefit History (Restricted Stock)",
    required: &[
        &["Record Type"],
        &["Grant Number"],
        &["Vest Date"],
        &["Taxable Gain"],
    ],
    read: read_etrade_rsu,
};

fn read_etrade_rsu(r: &mut Reader, header: &Header, at: usize) {
    let rows = r.rows(header, at);
    let kind = |rec: &Rec| {
        rec.text(&["Record Type"])
            .unwrap_or_default()
            .to_lowercase()
    };
    let grant_of = |rec: &Rec| rec.text(&["Grant Number"]).unwrap_or_default();
    // Net shares released, by (grant, date).
    let mut released: Vec<(String, NaiveDate, Dec)> = Vec::new();
    // Taxable gain, by (grant, vest period).
    let mut gains: Vec<(String, String, Dec)> = Vec::new();
    for (_, rec) in &rows {
        match kind(rec).as_str() {
            "event" => {
                let is_release = rec
                    .text(&["Event Type"])
                    .is_some_and(|t| t.eq_ignore_ascii_case("shares released"));
                if let (true, Ok(Some(d)), Ok(Some(q))) = (
                    is_release,
                    rec.date(&["Date"]),
                    rec.dec(&["Qty. or Amount", "Qty"]),
                ) {
                    released.push((grant_of(rec), d, q));
                }
            }
            "tax withholding" => {
                if let Ok(Some(g)) = rec.dec(&["Taxable Gain"]) {
                    let period = rec.text(&["Vest Period"]).unwrap_or_default();
                    gains.push((grant_of(rec), period, g));
                }
            }
            _ => {}
        }
    }
    let mut symbol = String::new();
    let mut future = 0;
    for (line, rec) in &rows {
        match kind(rec).as_str() {
            "grant" => {
                if let Ok(s) = r.symbol(rec, &["Symbol"]) {
                    symbol = s;
                }
                if let (Ok(Some(q)), Ok(s)) =
                    (rec.dec(&["Granted Qty."]), r.symbol(rec, &["Symbol"]))
                {
                    r.out.events.push(Event::Grant(Grant {
                        symbol: s,
                        grant_id: Some(grant_of(rec)).filter(|g| !g.is_empty()),
                        plan: Plan::Rsu,
                        date: rec.date(&["Grant Date"]).ok().flatten(),
                        shares: q,
                    }));
                }
            }
            "vest schedule" => {
                let label = rec.label();
                let grant = grant_of(rec);
                let period = rec.text(&["Vest Period"]).unwrap_or_default();
                let date = match rec.need_date(&["Vest Date"]) {
                    Ok(d) => d,
                    Err(e) => {
                        r.reject(*line, label, e);
                        continue;
                    }
                };
                // The vest row's own "Vested Qty." is the second column of
                // that name; "Released Qty" holds the same count.
                let vested_cols = header.positions(&["Vested Qty."]);
                let vested = vested_cols
                    .iter()
                    .rev()
                    .filter_map(|&i| rec.cells.get(i))
                    .find_map(|c| Dec::parse(c).filter(|d| d.is_positive()))
                    .or_else(|| {
                        rec.dec(&["Released Qty"])
                            .ok()
                            .flatten()
                            .filter(|d| d.is_positive())
                    });
                let Some(vested) = vested else {
                    if date > r.today {
                        future += 1;
                    }
                    continue; // not vested yet
                };
                let event = (|| -> std::result::Result<Event, String> {
                    if symbol.is_empty() {
                        return Err("no Grant row with a symbol above it".into());
                    }
                    let gain = gains
                        .iter()
                        .find(|(g, p, _)| *g == grant && *p == period)
                        .map(|(_, _, v)| *v)
                        .ok_or(
                            "no Tax Withholding row with the taxable gain (the value at vest)",
                        )?;
                    let fmv = gain.div(vested).ok_or("vested quantity is zero")?;
                    let net = released
                        .iter()
                        .find(|(g, d, _)| *g == grant && *d == date)
                        .map(|(_, _, q)| *q)
                        .ok_or(
                            "no `Shares released` event for this vest: the net shares are unknown",
                        )?;
                    let (withheld, net) = split_shares(vested, None, Some(net))?;
                    Ok(Event::Vest(Vest {
                        symbol: symbol.clone(),
                        grant_id: Some(grant.clone()).filter(|g| !g.is_empty()),
                        date,
                        shares: vested,
                        fmv,
                        withheld,
                        net,
                        cover_price: None,
                        currency: usd(),
                        inr_rate: None,
                    }))
                })();
                r.push(*line, label, event);
            }
            _ => {}
        }
    }
    if future > 0 {
        r.out.notes.push(format!(
            "{future} future vest date(s) in the Restricted Stock tab were not read as a schedule; add them with `equity-comp grant add`."
        ));
    }
}

// ── Schwab Equity Award Center ──

const SCHWAB_PARENT: &[&str] = &[
    "Date",
    "Action",
    "Symbol",
    "Description",
    "Quantity",
    "FeesAndCommissions",
    "DisbursementElection",
    "Amount",
];

/// Equity Award Center → History → Transactions → Export (CSV). A parent
/// row per transaction (`Lapse`, `Deposit`, `Sale`, ...), then detail rows
/// with every parent column blank.
const SCHWAB: Layout = Layout {
    name: "Schwab Equity Award Center transactions",
    required: &[&["Date"], &["Action"], &["Symbol"], &["Quantity"]],
    read: read_schwab,
};

fn read_schwab(r: &mut Reader, header: &Header, at: usize) {
    let rows = r.rows(header, at);
    let is_parent = |rec: &Rec| SCHWAB_PARENT.iter().any(|c| rec.text(&[c]).is_some());
    // Group detail rows under their parent.
    let mut groups: Vec<(usize, &Rec, Vec<&Rec>)> = Vec::new();
    for (line, rec) in &rows {
        if is_parent(rec) {
            groups.push((*line, rec, Vec::new()));
        } else if let Some(g) = groups.last_mut() {
            g.2.push(rec);
        }
    }
    let mut lapses: Vec<(String, NaiveDate)> = Vec::new();
    let mut deposits: Vec<(usize, Event, String)> = Vec::new();
    for (line, parent, details) in &groups {
        let action = parent.text(&["Action"]).unwrap_or_default().to_lowercase();
        let label = parent.label();
        let parent_fields =
            (|| -> std::result::Result<(String, NaiveDate, Option<Dec>), String> {
                Ok((
                    r.symbol(parent, &["Symbol"])?,
                    parent.need_date(&["Date"])?,
                    parent.dec(&["Quantity"])?,
                ))
            })();
        let wanted = matches!(
            action.as_str(),
            "lapse" | "deposit" | "sale" | "sell" | "quick sale" | "forced quick sell"
        );
        if !wanted {
            continue;
        }
        let (symbol, date, quantity) = match parent_fields {
            Ok(f) => f,
            Err(e) => {
                r.reject(*line, label, e);
                continue;
            }
        };
        if details.is_empty() {
            r.reject(*line, label, "no detail rows under the transaction");
            continue;
        }
        match action.as_str() {
            "lapse" => {
                for d in details {
                    let event = (|| -> std::result::Result<Event, String> {
                        let withheld = d.dec(&["SharesSoldWithheldForTaxes"])?.unwrap_or(Dec::ZERO);
                        let net = d.need_dec(&["NetSharesDeposited"])?;
                        let shares = match (details.len(), quantity) {
                            (1, Some(q)) => q,
                            _ => withheld
                                .checked_add(net)
                                .ok_or("share count out of range")?,
                        };
                        let fmv = d
                            .dec(&["FairMarketValuePrice", "VestFairMarketValue"])?
                            .ok_or("no FairMarketValuePrice (the value at vest)")?;
                        let sale_price = d.dec(&["SalePrice"])?;
                        Ok(Event::Vest(Vest {
                            symbol: symbol.clone(),
                            grant_id: d.text(&["AwardId", "AwardName", "GrantId"]),
                            date,
                            shares,
                            fmv,
                            withheld,
                            net,
                            cover_price: sale_price.filter(|_| withheld.is_positive()),
                            currency: usd(),
                            inr_rate: None,
                        }))
                    })();
                    if event.is_ok() {
                        lapses.push((symbol.clone(), date));
                    }
                    r.push(*line, label.clone(), event);
                }
            }
            "deposit" => {
                let description = parent.text(&["Description"]).unwrap_or_default();
                let d = details[0];
                let event = (|| -> std::result::Result<Event, String> {
                    let shares = quantity.ok_or("no Quantity")?;
                    if description.to_uppercase().contains("ESPP") {
                        Ok(Event::Purchase(Purchase {
                            symbol: symbol.clone(),
                            grant_id: d.text(&["GrantId", "AwardId"]),
                            offering_date: d.date(&["SubscriptionDate"])?,
                            date: d.date(&["PurchaseDate"])?.unwrap_or(date),
                            shares,
                            price: d.need_dec(&["PurchasePrice"])?,
                            fmv: d
                                .dec(&["PurchaseFairMarketValue"])?
                                .ok_or("no PurchaseFairMarketValue (the cost basis)")?,
                            offering_fmv: d.dec(&["SubscriptionFairMarketValue"])?,
                            discount_pct: None,
                            grant_price: None,
                            withheld: Dec::ZERO,
                            net: shares,
                            cover_price: None,
                            currency: usd(),
                            inr_rate: None,
                        }))
                    } else {
                        let vest_date = d.date(&["VestDate"])?.unwrap_or(date);
                        Ok(Event::Vest(Vest {
                            symbol: symbol.clone(),
                            grant_id: d.text(&["AwardId", "GrantId"]),
                            date: vest_date,
                            shares,
                            fmv: d
                                .dec(&["VestFairMarketValue"])?
                                .ok_or("no VestFairMarketValue (the value at vest)")?,
                            withheld: Dec::ZERO,
                            net: shares,
                            cover_price: None,
                            currency: usd(),
                            inr_rate: None,
                        }))
                    }
                })();
                match event {
                    Ok(e) => deposits.push((*line, e, label)),
                    Err(e) => r.reject(*line, label, e),
                }
            }
            _ => {
                // A sale: fees on the parent, one detail row per lot.
                let fees = parent.dec(&["FeesAndCommissions"]).ok().flatten();
                let lots: Vec<Option<Dec>> = details
                    .iter()
                    .map(|d| d.dec(&["Shares"]).ok().flatten())
                    .collect();
                let fee_parts = allocate(fees.unwrap_or(Dec::ZERO).abs_dec(), &lots);
                for (i, d) in details.iter().enumerate() {
                    let event = (|| -> std::result::Result<Event, String> {
                        let plan = plan_of(d.text(&["Type"]));
                        Ok(Event::Sale(Sale {
                            symbol: symbol.clone(),
                            plan,
                            date,
                            shares: d.need_dec(&["Shares"])?,
                            price: d.need_dec(&["SalePrice"])?,
                            fees: fee_parts[i].filter(|f| f.is_positive()),
                            acquired: match plan {
                                Some(Plan::Espp) => d.date(&["PurchaseDate"])?,
                                _ => d.date(&["VestDate"])?,
                            },
                            reported_basis: None,
                            sell_to_cover: false,
                            vest_fmv: d.dec(&["VestFairMarketValue"])?,
                            purchase_price: d.dec(&["PurchasePrice"])?,
                            purchase_fmv: d.dec(&["PurchaseFairMarketValue"])?,
                            offering_date: d.date(&["SubscriptionDate"])?,
                            offering_fmv: d.dec(&["SubscriptionFairMarketValue"])?,
                            discount_pct: None,
                            grant_price: None,
                            grant_id: d.text(&["GrantId", "AwardId"]),
                            currency: usd(),
                            inr_rate: None,
                        }))
                    })();
                    r.push(*line, label.clone(), event);
                }
            }
        }
    }
    // An RSU deposit repeats a lapse (the vest's net shares): kept only
    // when the file has no lapse for that vest.
    for (line, event, label) in deposits {
        if let Event::Vest(v) = &event
            && lapses.iter().any(|(s, d)| *s == v.symbol && *d == v.date)
        {
            continue;
        }
        r.push(line, label, Ok(event));
    }
}

impl Dec {
    fn abs_dec(self) -> Dec {
        Dec(self.0.saturating_abs())
    }
}

/// Split `total` across lots in proportion to their shares, exactly (the
/// parts add up to `total`); `None` for a lot without a share count.
fn allocate(total: Dec, shares: &[Option<Dec>]) -> Vec<Option<Dec>> {
    let sum: i128 = shares.iter().flatten().map(|s| i128::from(s.0)).sum();
    if sum <= 0 {
        return shares.iter().map(|_| None).collect();
    }
    let mut left = total.0;
    let last = shares.iter().rposition(Option::is_some);
    shares
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let s = (*s)?;
            if Some(i) == last {
                return Some(Dec(left));
            }
            let part = round_div(i128::from(total.0) * i128::from(s.0), sum)?;
            left -= part;
            Some(Dec(part))
        })
        .collect()
}

// ── Shareworks ──

/// Releases report: one row per release (vest).
const SW_RELEASES: Layout = Layout {
    name: "Shareworks releases report",
    required: &[
        &["Release Date"],
        &["Release Price"],
        &["Released", "Shares Released"],
    ],
    read: read_sw_releases,
};

fn read_sw_releases(r: &mut Reader, header: &Header, at: usize) {
    for (line, rec) in r.rows(header, at) {
        // Title, sub-total and disclaimer rows have no release date.
        if !matches!(rec.date(&["Release Date"]), Ok(Some(_))) {
            continue;
        }
        let label = rec.label();
        let event = (|| -> std::result::Result<Event, String> {
            let shares = rec.need_dec(&["Released", "Shares Released"])?;
            let issued = rec.dec(&["Issued", "Issued Units", "Shares Issued", "Net Issued"])?;
            let withheld = rec.dec(&["Net Withheld", "Withheld"])?.unwrap_or(Dec::ZERO);
            let sold = rec.dec(&["Sold"])?.unwrap_or(Dec::ZERO);
            let net = match issued {
                Some(n) => n,
                None => shares
                    .checked_sub(withheld)
                    .and_then(|x| x.checked_sub(sold))
                    .ok_or("share count out of range")?,
            };
            let (withheld, net) = split_shares(shares, None, Some(net))?;
            Ok(Event::Vest(Vest {
                symbol: r.symbol(&rec, &["Symbol", "Ticker", "Security"])
                    .map_err(|_| "no symbol column (Shareworks reports name the company in the title: add a Symbol column)".to_string())?,
                grant_id: rec.text(&["Grant Name", "Grant ID", "Award ID"]),
                date: rec.need_date(&["Release Date"])?,
                shares,
                fmv: rec
                    .dec(&["Release Price"])?
                    .ok_or("no Release Price (the value at vest)")?,
                withheld,
                net,
                cover_price: None,
                currency: currency_of(&rec, &["Currency"]),
                inr_rate: None,
            }))
        })();
        r.push(line, label, event);
    }
}

/// ESPP purchase report.
const SW_PURCHASES: Layout = Layout {
    name: "Shareworks ESPP purchase report",
    required: &[
        &["Purchase Date"],
        &["Purchase Date FMV"],
        &["Purchase Price"],
        &["Shares Purchased", "Purchased Quantity"],
    ],
    read: read_sw_purchases,
};

fn read_sw_purchases(r: &mut Reader, header: &Header, at: usize) {
    for (line, rec) in r.rows(header, at) {
        if !matches!(rec.date(&["Purchase Date"]), Ok(Some(_))) {
            continue;
        }
        let label = rec.label();
        let event = (|| -> std::result::Result<Event, String> {
            let shares = rec.need_dec(&["Shares Purchased", "Purchased Quantity"])?;
            let (withheld, net) = split_shares(
                shares,
                rec.dec(&["Shares Withheld", "Withheld"])?,
                rec.dec(&["Net Shares", "Shares Issued"])?,
            )?;
            Ok(Event::Purchase(Purchase {
                symbol: r
                    .symbol(&rec, &["Symbol", "Ticker", "Security"])
                    .map_err(|_| "no symbol column (add a Symbol column)".to_string())?,
                grant_id: rec.text(&["Offering Period", "Plan Name"]),
                offering_date: rec.date(&["Subscription Date", "Offering Date", "Grant Date"])?,
                date: rec.need_date(&["Purchase Date"])?,
                shares,
                price: rec.need_dec(&["Purchase Price"])?,
                fmv: rec
                    .dec(&["Purchase Date FMV"])?
                    .ok_or("no Purchase Date FMV (the cost basis)")?,
                offering_fmv: rec.dec(&[
                    "Subscription Date FMV",
                    "Offering Date FMV",
                    "Grant Date FMV",
                ])?,
                discount_pct: rec.dec(&["Discount", "Discount Percent"])?,
                grant_price: None,
                withheld,
                net,
                cover_price: None,
                currency: currency_of(&rec, &["Currency"]),
                inr_rate: None,
            }))
        })();
        r.push(line, label, event);
    }
}

/// RSU and ESPP sales reports (one layout: ESPP sales carry purchase
/// columns, RSU sales an acquisition date and cost basis).
const SW_SALES: Layout = Layout {
    name: "Shareworks sales report",
    required: &[&["Sale Date"], &["Sale Quantity"], &["Sale Price"]],
    read: read_sw_sales,
};

fn read_sw_sales(r: &mut Reader, header: &Header, at: usize) {
    let espp = header.has(&["Purchase Date FMV"]);
    for (line, rec) in r.rows(header, at) {
        if !matches!(rec.date(&["Sale Date"]), Ok(Some(_))) {
            continue;
        }
        let label = rec.label();
        let event = (|| -> std::result::Result<Event, String> {
            let shares = rec.need_dec(&["Sale Quantity"])?;
            let price = rec.need_dec(&["Sale Price"])?;
            // Fees: gross proceeds less the net proceeds reported.
            let fees = match rec.dec(&["Sale Net Proceeds", "Net Proceeds"])? {
                Some(net) => {
                    let gross = shares.mul(price).ok_or("proceeds out of range")?;
                    gross.checked_sub(net).filter(|f| f.0 >= 0)
                }
                None => None,
            };
            let basis = rec.dec(&["Cost Basis per Share", "Cost Basis Per Share"])?;
            Ok(Event::Sale(Sale {
                symbol: r
                    .symbol(&rec, &["Symbol", "Ticker", "Security"])
                    .map_err(|_| "no symbol column (add a Symbol column)".to_string())?,
                plan: Some(if espp { Plan::Espp } else { Plan::Rsu }),
                date: rec.need_date(&["Sale Date"])?,
                shares,
                price,
                fees,
                acquired: rec.date(&["Acquisition Date", "Purchase Date", "Release Date"])?,
                reported_basis: basis,
                sell_to_cover: yes(rec.text(&["Sale Type", "Transaction Type"])),
                vest_fmv: if espp { None } else { basis },
                purchase_price: rec.dec(&["Purchase Price"])?,
                purchase_fmv: rec.dec(&["Purchase Date FMV"])?,
                offering_date: rec.date(&["Subscription Date", "Offering Date"])?,
                offering_fmv: rec.dec(&["Subscription Date FMV", "Offering Date FMV"])?,
                discount_pct: None,
                grant_price: None,
                grant_id: rec.text(&["Grant Name", "Grant ID"]),
                currency: currency_of(&rec, &["Currency"]),
                inr_rate: None,
            }))
        })();
        r.push(line, label, event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    fn dec(s: &str) -> Dec {
        Dec::parse(s).unwrap()
    }

    fn opts(today: &str) -> Options {
        Options {
            today: d(today),
            symbol: None,
        }
    }

    #[test]
    fn decimals_parse_exactly() {
        assert_eq!(dec("1234.5678"), Dec(1_234_567_800));
        assert_eq!(dec("$1,234.56"), Dec(1_234_560_000));
        assert_eq!(dec("(12.50)"), Dec(-12_500_000));
        assert_eq!(dec("15%"), Dec::units(15));
        assert_eq!(dec("USD 12.30"), Dec(12_300_000));
        assert_eq!(dec("1.5E-2"), Dec(15_000));
        assert_eq!(dec("45.689999999999998"), Dec(45_690_000));
        assert_eq!(dec(".5"), Dec(500_000));
        assert_eq!(dec("0.0000005"), Dec(1));
        for bad in ["", "--", "N/A", "abc", "1.2.3", "1e999", "99999999999999"] {
            assert_eq!(Dec::parse(bad), None, "{bad}");
        }
        assert_eq!(dec("12.5").to_string(), "12.5");
        assert_eq!(dec("-0.25").to_string(), "-0.25");
        assert_eq!(Dec::units(100).to_string(), "100");
    }

    #[test]
    fn arithmetic_rounds_once_to_the_cent() {
        // 12.3456 shares at $101.235 = $1,249.807... → 124,981 cents.
        assert_eq!(dec("12.3456").times_minor(dec("101.235")), Some(124_981));
        assert_eq!(dec("100").times_minor(dec("0.005")), Some(50));
        assert_eq!(dec("3000").div(dec("100")), Some(dec("30")));
        assert_eq!(dec("1").div(Dec::ZERO), None);
        assert_eq!(dec("12.345").to_minor(), Some(1235));
        assert_eq!(dec("-12.345").to_minor(), Some(-1235));
    }

    #[test]
    fn decimals_round_trip_through_json() {
        let v = serde_json::to_string(&dec("101.2345")).unwrap();
        assert_eq!(v, "\"101.2345\"");
        assert_eq!(serde_json::from_str::<Dec>(&v).unwrap(), dec("101.2345"));
        assert_eq!(serde_json::from_str::<Dec>("7").unwrap(), Dec::units(7));
    }

    #[test]
    fn dates_in_every_export_style() {
        for s in [
            "2024-03-15",
            "03/15/2024",
            "03/15/24",
            "15-MAR-2024",
            "15-Mar-2024",
            "Mar 15, 2024",
            "2024-03-15 00:00:00",
            "45366",
            "45366.0",
        ] {
            assert_eq!(parse_date(s), Some(d("2024-03-15")), "{s}");
        }
        assert_eq!(parse_date("not a date"), None);
        assert_eq!(parse_date("15"), None);
    }

    #[test]
    fn csv_handles_quotes_and_line_breaks() {
        let t = csv_table(
            "",
            "\u{feff}a,b\r\n\"x, y\",\"say \"\"hi\"\"\"\n\"two\nlines\",3",
        );
        assert_eq!(t.rows.len(), 3);
        assert_eq!(t.rows[1], vec!["x, y", "say \"hi\""]);
        assert_eq!(t.rows[2], vec!["two\nlines", "3"]);
    }

    #[test]
    fn a_vest_without_fmv_is_rejected_not_imported_at_zero() {
        let csv =
            "type,symbol,date,shares,fmv\nvest,ACME,2024-03-15,10,\nvest,ACME,2024-06-15,10,0\n";
        let p = parse(Format::Generic, &[csv_table("", csv)], &opts("2026-01-01")).unwrap();
        assert!(p.events.is_empty(), "{:?}", p.events);
        assert_eq!(p.rejected.len(), 2);
        assert!(
            p.rejected[0].why.contains("fair market value"),
            "{:?}",
            p.rejected
        );
        assert_eq!(p.rejected[0].line, 2);
    }

    #[test]
    fn future_vest_rows_are_the_schedule() {
        let csv =
            "type,symbol,date,shares\nvest,ACME,2027-03-15,25\nscheduled,ACME,2027-06-15,25\n";
        let p = parse(Format::Generic, &[csv_table("", csv)], &opts("2026-01-01")).unwrap();
        assert_eq!(p.events.len(), 2);
        assert!(p.events.iter().all(|e| matches!(e, Event::Scheduled(_))));
    }

    #[test]
    fn unknown_layout_names_the_missing_columns() {
        let err = parse(
            Format::Etrade,
            &[csv_table("", "a,b\n1,2\n")],
            &opts("2026-01-01"),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("Date Sold") && err.contains("Purchase Date FMV"),
            "{err}"
        );
        let err = parse(
            Format::Generic,
            &[csv_table("", "type,symbol\n")],
            &opts("2026-01-01"),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("date") && err.contains("shares"), "{err}");
    }

    #[test]
    fn fees_split_exactly_across_lots() {
        let parts = allocate(dec("10"), &[Some(dec("1")), Some(dec("2")), None]);
        assert_eq!(
            parts,
            vec![Some(dec("3.333333")), Some(dec("6.666667")), None]
        );
    }

    #[test]
    fn checks_catch_bad_share_counts() {
        let csv =
            "type,symbol,date,shares,fmv,withheld,net_shares\nvest,ACME,2024-03-15,10,50,4,7\n";
        let p = parse(Format::Generic, &[csv_table("", csv)], &opts("2026-01-01")).unwrap();
        assert_eq!(p.rejected.len(), 1);
        assert!(p.rejected[0].why.contains("more than"), "{:?}", p.rejected);
    }

    // ── Fixtures: small synthetic files, one per layout ──

    fn read(format: Format, text: &str) -> Parsed {
        parse(format, &[csv_table("", text)], &opts("2026-11-30")).unwrap()
    }

    fn vests(p: &Parsed) -> Vec<&Vest> {
        p.events
            .iter()
            .filter_map(|e| match e {
                Event::Vest(v) => Some(v),
                _ => None,
            })
            .collect()
    }

    fn purchases(p: &Parsed) -> Vec<&Purchase> {
        p.events
            .iter()
            .filter_map(|e| match e {
                Event::Purchase(v) => Some(v),
                _ => None,
            })
            .collect()
    }

    fn sales(p: &Parsed) -> Vec<&Sale> {
        p.events
            .iter()
            .filter_map(|e| match e {
                Event::Sale(v) => Some(v),
                _ => None,
            })
            .collect()
    }

    fn scheduled(p: &Parsed) -> usize {
        p.events
            .iter()
            .filter(|e| matches!(e, Event::Scheduled(_)))
            .count()
    }

    #[test]
    fn generic_fixture() {
        let p = read(Format::Generic, include_str!("fixtures/generic.csv"));
        // The past vest with no FMV is reported, not imported at zero.
        assert_eq!(p.rejected.len(), 1, "{:?}", p.rejected);
        assert_eq!(p.rejected[0].line, 10);
        assert!(p.rejected[0].why.contains("fair market value"));
        assert!(matches!(&p.events[0], Event::Grant(g) if g.shares == dec("400")));
        let v = vests(&p);
        assert_eq!(v.len(), 2);
        assert_eq!((v[0].withheld, v[0].net), (dec("37"), dec("63")));
        assert_eq!(v[0].cover_price, Some(dec("152.10")));
        let e = purchases(&p);
        assert_eq!(e[0].shares, dec("18.5"));
        assert_eq!((e[0].price, e[0].fmv), (dec("127.5"), dec("170")));
        assert_eq!(
            (e[0].offering_fmv, e[0].discount_pct),
            (Some(dec("150")), Some(dec("15")))
        );
        let s = sales(&p);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].plan, Some(Plan::Rsu));
        assert_eq!(s[0].acquired, Some(d("2024-02-15")));
        assert_eq!(
            (s[0].fees, s[0].reported_basis),
            (Some(dec("1.2")), Some(Dec::ZERO))
        );
        assert_eq!(s[1].plan, Some(Plan::Espp));
        // Two future vests: one `scheduled`, one `vest` with no value yet.
        assert_eq!(scheduled(&p), 2);
    }

    #[test]
    fn etrade_benefit_history_espp_tab() {
        let p = read(
            Format::Etrade,
            include_str!("fixtures/etrade_benefit_espp.csv"),
        );
        let e = purchases(&p);
        assert_eq!(e.len(), 2, "{:?}", p.events);
        assert_eq!(e[0].shares, dec("24.1234"));
        assert_eq!((e[0].price, e[0].fmv), (dec("85"), dec("118.5")));
        assert_eq!(e[0].offering_date, Some(d("2023-01-03")));
        assert_eq!(e[0].offering_fmv, Some(dec("100")));
        assert_eq!(e[0].discount_pct, Some(dec("15")));
        // The purchase with no Purchase Date FMV is rejected.
        assert_eq!(p.rejected.len(), 1);
        assert!(p.rejected[0].why.contains("Purchase Date FMV"));
        assert!(p.notes.iter().any(|n| n.contains("best effort")));
    }

    #[test]
    fn etrade_benefit_history_restricted_stock_tab() {
        let p = read(
            Format::Etrade,
            include_str!("fixtures/etrade_benefit_rsu.csv"),
        );
        assert!(p.rejected.is_empty(), "{:?}", p.rejected);
        let v = vests(&p);
        assert_eq!(v.len(), 2);
        // FMV is the taxable gain over the shares vested; the net is the
        // `Shares released` event.
        assert_eq!((v[0].date, v[0].fmv), (d("2024-02-15"), dec("152.4")));
        assert_eq!(
            (v[0].shares, v[0].withheld, v[0].net),
            (dec("100"), dec("37"), dec("63"))
        );
        assert_eq!(v[1].fmv, dec("163.8"));
        assert_eq!(v[0].grant_id.as_deref(), Some("R0001"));
        assert!(matches!(&p.events[0], Event::Grant(g) if g.shares == dec("400")));
        assert!(
            p.notes.iter().any(|n| n.contains("2 future vest")),
            "{:?}",
            p.notes
        );
    }

    #[test]
    fn etrade_gains_and_losses() {
        let p = read(Format::Etrade, include_str!("fixtures/etrade_gains.csv"));
        let s = sales(&p);
        assert_eq!(s.len(), 3, "{:?}", p.rejected);
        assert_eq!(s[0].vest_fmv, Some(dec("163.8")));
        assert_eq!(s[0].reported_basis, Some(Dec::ZERO));
        assert!(s[1].sell_to_cover && !s[0].sell_to_cover);
        let espp = s[2];
        assert_eq!(espp.plan, Some(Plan::Espp));
        assert_eq!(
            (espp.purchase_price, espp.purchase_fmv),
            (Some(dec("85")), Some(dec("118.5")))
        );
        assert_eq!(
            (espp.offering_date, espp.offering_fmv),
            (Some(d("2023-01-03")), Some(dec("100")))
        );
        // Stock options are refused by name.
        assert_eq!(p.rejected.len(), 1);
        assert!(p.rejected[0].why.contains("SO"));
    }

    #[test]
    fn schwab_equity_award_center() {
        let p = read(Format::Schwab, include_str!("fixtures/schwab.csv"));
        assert!(p.rejected.is_empty(), "{:?}", p.rejected);
        let v = vests(&p);
        // The lapse, and the September deposit (no lapse in the file); the
        // March deposit repeats the lapse.
        assert_eq!(v.len(), 2, "{v:?}");
        assert_eq!(
            (v[0].shares, v[0].withheld, v[0].net),
            (dec("50"), dec("19"), dec("31"))
        );
        assert_eq!(
            (v[0].fmv, v[0].cover_price),
            (dec("140"), Some(dec("139.8")))
        );
        assert_eq!((v[1].date, v[1].net), (d("2024-09-15"), dec("20")));
        let e = purchases(&p);
        assert_eq!(
            (e[0].shares, e[0].price, e[0].fmv),
            (dec("12.5"), dec("127.5"), dec("165"))
        );
        assert_eq!(e[0].offering_fmv, Some(dec("150")));
        let s = sales(&p);
        assert_eq!(s.len(), 2);
        assert_eq!(
            (s[0].plan, s[0].acquired),
            (Some(Plan::Rsu), Some(d("2024-03-15")))
        );
        assert_eq!(s[1].plan, Some(Plan::Espp));
        // $0.12 of fees split by shares, exactly.
        let fees: i64 = s.iter().map(|x| x.fees.unwrap().0).sum();
        assert_eq!(Dec(fees), dec("0.12"));
    }

    #[test]
    fn fidelity_transaction_history() {
        let p = read(Format::Fidelity, include_str!("fixtures/fidelity.csv"));
        assert!(p.rejected.is_empty(), "{:?}", p.rejected);
        let v = vests(&p);
        assert_eq!(
            (v[0].shares, v[0].withheld, v[0].net),
            (dec("40"), dec("15"), dec("25"))
        );
        assert_eq!(v[0].fmv, dec("212.3"));
        let e = purchases(&p);
        assert_eq!((e[0].price, e[0].fmv), (dec("180.2"), dec("220")));
        assert_eq!(sales(&p)[0].acquired, Some(d("2024-03-01")));
        assert_eq!(scheduled(&p), 1);
    }

    #[test]
    fn shareworks_reports() {
        let tables = [
            csv_table("Releases", include_str!("fixtures/shareworks_releases.csv")),
            csv_table(
                "ESPP Purchase",
                include_str!("fixtures/shareworks_purchases.csv"),
            ),
            csv_table("RSU Sales", include_str!("fixtures/shareworks_sales.csv")),
        ];
        let p = parse(Format::Shareworks, &tables, &opts("2026-11-30")).unwrap();
        let v = vests(&p);
        assert_eq!(v.len(), 2);
        assert_eq!(
            (v[0].fmv, v[0].withheld, v[0].net),
            (dec("61.25"), dec("36"), dec("64"))
        );
        // No Issued figure: released less withheld and sold.
        assert_eq!(v[1].net, dec("64"));
        assert_eq!(p.rejected.len(), 1);
        assert!(p.rejected[0].why.contains("Release Price"));
        assert_eq!(p.rejected[0].sheet, "Releases");
        let e = purchases(&p);
        assert_eq!(
            (e[0].shares, e[0].offering_fmv),
            (dec("40.1123"), Some(dec("55")))
        );
        let s = sales(&p);
        assert_eq!(
            (s[0].vest_fmv, s[0].fees),
            (Some(dec("61.25")), Some(dec("0.5")))
        );
    }

    #[test]
    fn symbol_from_the_command_line_fills_a_file_without_one() {
        let csv = "Release Date,Release Price,Released,Net Withheld\n2024-03-01,61.25,100,36\n";
        let o = Options {
            today: d("2026-11-30"),
            symbol: Some("acme".into()),
        };
        let p = parse(Format::Shareworks, &[csv_table("", csv)], &o).unwrap();
        assert_eq!(vests(&p)[0].symbol, "ACME");
        let p = parse(
            Format::Shareworks,
            &[csv_table("", csv)],
            &opts("2026-11-30"),
        )
        .unwrap();
        assert!(p.rejected[0].why.contains("Symbol"), "{:?}", p.rejected);
    }
}
