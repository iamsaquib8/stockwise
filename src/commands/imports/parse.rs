//! The parsers behind `import groww`, `import upstox` and `import cas`:
//! Groww and Upstox holdings exports, and CAMS / KFintech consolidated account
//! statements (CAS) in casparser's JSON or CSV form, plus the CSV helpers every
//! holdings import shares. Text in, rows out, no I/O.
//!
//! This file uses nothing else from the crate (only `std`, `anyhow`, `chrono`
//! and `serde_json`), so `fuzz/` can compile it on its own with `#[path]`. The
//! one step that needs the market tables, turning a broker's ticker into a
//! portfolio symbol, is passed in by the caller. Keep `crate::` paths out of
//! this file (tests excepted).

use anyhow::{Context, Result, bail};

/// One dated transaction from a CAS, for lot-level import.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Txn {
    /// `YYYY-MM-DD`.
    pub date: String,
    pub qty: f64,
    /// Price per unit including charges (cash paid / units).
    pub price: f64,
    pub sell: bool,
}

/// One holding read from an import file.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ParsedRow {
    /// Portfolio symbol (`RELIANCE.NS`, `MF:118955`), or empty when only an
    /// ISIN is known and it still has to be looked up.
    pub symbol: String,
    pub isin: Option<String>,
    /// Display name (company or scheme), when the file has one.
    pub name: Option<String>,
    pub qty: f64,
    /// Average cost per unit. `None` when the file has no cost (a demat or
    /// summary CAS): an existing holding then gets its quantity updated and
    /// keeps its cost; a new one is skipped.
    pub avg_cost: Option<f64>,
    /// "shares" or "units".
    pub unit: &'static str,
    /// Every transaction behind `qty`, when the file has them all (a CAS
    /// from the first purchase). Empty for snapshots.
    pub history: Vec<Txn>,
}

/// A row that could not be imported, and why.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Skipped {
    pub what: String,
    pub why: String,
}

#[derive(Debug, Default)]
pub(crate) struct Parsed {
    pub rows: Vec<ParsedRow>,
    pub skipped: Vec<Skipped>,
}

/// Parse a number as exported by Indian brokers: `1,234.50`, `₹ 1,234.50`,
/// `"(12.5)"`, `-`.
fn number(s: &str) -> Option<f64> {
    let t: String = s
        .trim()
        .trim_matches('"')
        .chars()
        .filter(|c| !matches!(c, ',' | '₹' | ' ' | '\u{a0}'))
        .collect();
    let (neg, t) = match t.strip_prefix('(').and_then(|x| x.strip_suffix(')')) {
        Some(inner) => (true, inner.to_string()),
        None => (false, t),
    };
    let v: f64 = t.parse().ok()?;
    v.is_finite().then_some(if neg { -v } else { v })
}

fn is_isin(s: &str) -> bool {
    let s = s.trim();
    // Check characters, not byte offsets: a cell such as `₹12,34,567` is 12
    // bytes long but has no character boundary at byte 2.
    s.len() == 12
        && s.is_ascii()
        && s.chars().take(2).all(|c| c.is_ascii_uppercase())
        && s.chars().all(|c| c.is_ascii_alphanumeric())
}

/// Find the header row: exports often start with a few lines of account
/// details (name, client code, statement date) before the table.
fn find_header(lines: &[&str], groups: &[&[&str]]) -> Option<(usize, Vec<String>)> {
    lines.iter().take(40).enumerate().find_map(|(i, line)| {
        let cols = parse_csv_header(line);
        groups
            .iter()
            .all(|names| find_col(&cols, names).is_some())
            .then_some((i, cols))
    })
}

/// Column layout of a stock holdings export.
struct StockLayout {
    broker: &'static str,
    /// Expected columns, for the error message.
    expected: &'static str,
    symbol: &'static [&'static str],
    isin: &'static [&'static str],
    name: &'static [&'static str],
    qty: &'static [&'static str],
    avg: &'static [&'static str],
}

/// Groww → Stocks → Holdings → Download, then save the sheet as CSV.
const GROWW: StockLayout = StockLayout {
    broker: "Groww",
    expected: "Stock Name, ISIN, Quantity, Average buy price",
    symbol: &["symbol", "nse symbol", "trading symbol"],
    isin: &["isin"],
    name: &["stock name", "company name", "name"],
    qty: &["quantity", "qty", "shares"],
    avg: &[
        "average buy price",
        "avg buy price",
        "average price",
        "avg. buy price",
        "avg price",
        "buy price",
    ],
};

/// Upstox → Portfolio → Holdings → Download.
const UPSTOX: StockLayout = StockLayout {
    broker: "Upstox",
    expected: "Symbol / Scrip Name / ISIN, Qty, Avg. Price",
    symbol: &["symbol", "trading symbol", "tradingsymbol", "scrip code"],
    isin: &["isin"],
    name: &[
        "scrip name",
        "company name",
        "instrument",
        "stock name",
        "name",
    ],
    qty: &["quantity", "qty", "net qty", "shares"],
    avg: &[
        "avg. price",
        "avg price",
        "average price",
        "avg. cost",
        "avg cost",
        "average cost",
        "buy avg",
    ],
};

fn parse_stock_export(
    content: &str,
    layout: &StockLayout,
    to_symbol: &dyn Fn(&str) -> String,
) -> Result<Parsed> {
    let lines: Vec<&str> = content
        .lines()
        .map(|l| l.trim_start_matches('\u{feff}'))
        .collect();
    let any_symbol: Vec<&str> = layout
        .symbol
        .iter()
        .chain(layout.isin)
        .chain(layout.name)
        .copied()
        .collect();
    let Some((h, cols)) = find_header(&lines, &[&any_symbol, layout.qty, layout.avg]) else {
        bail!(
            "Could not detect {} CSV/Excel columns. Expected: {}.",
            layout.broker,
            layout.expected
        );
    };
    let sym_col = find_col(&cols, layout.symbol);
    let isin_col = find_col(&cols, layout.isin);
    let name_col = find_col(&cols, layout.name);
    let qty_col = find_col(&cols, layout.qty).expect("checked by find_header");
    let avg_col = find_col(&cols, layout.avg).expect("checked by find_header");

    let mut out = Parsed::default();
    for line in &lines[h + 1..] {
        let fields = parse_csv_row(line);
        let get = |c: Option<usize>| {
            c.and_then(|i| fields.get(i))
                .map(|f| f.trim().trim_matches('"').trim().to_string())
                .filter(|f| !f.is_empty() && f != "-")
        };
        let name = get(name_col);
        let isin = get(isin_col).filter(|s| is_isin(s));
        // A name column that holds a ticker (no spaces) is a symbol too.
        let symbol = get(sym_col).or_else(|| {
            name.clone()
                .filter(|n| isin.is_none() && !n.contains(' ') && n.len() <= 20)
        });
        if symbol.is_none() && isin.is_none() && name.is_none() {
            continue; // blank or footer line
        }
        let label = name
            .clone()
            .or_else(|| symbol.clone())
            .or_else(|| isin.clone())
            .unwrap_or_default();
        // Totals, and Groww's "NA" filler rows.
        if label.to_lowercase().starts_with("total") || label.eq_ignore_ascii_case("NA") {
            continue;
        }
        let qty = get(Some(qty_col)).and_then(|q| number(&q)).unwrap_or(0.0);
        let avg = get(Some(avg_col)).and_then(|a| number(&a)).unwrap_or(0.0);
        if qty <= 0.0 || avg <= 0.0 {
            out.skipped.push(Skipped {
                what: label,
                why: "no positive quantity and average price".into(),
            });
            continue;
        }
        if symbol.is_none() && isin.is_none() {
            out.skipped.push(Skipped {
                what: label,
                why: "no symbol or ISIN — add it with `portfolio add`".into(),
            });
            continue;
        }
        out.rows.push(ParsedRow {
            symbol: symbol.map(|s| to_symbol(&s)).unwrap_or_default(),
            isin,
            name,
            qty,
            avg_cost: Some(avg),
            unit: "shares",
            history: Vec::new(),
        });
    }
    Ok(out)
}

/// A Groww holdings export. `to_symbol` turns a ticker from the file into a
/// portfolio symbol (`RELIANCE` → `RELIANCE.NS`).
pub(crate) fn parse_groww(content: &str, to_symbol: &dyn Fn(&str) -> String) -> Result<Parsed> {
    parse_stock_export(content, &GROWW, to_symbol)
}

/// An Upstox holdings export; `to_symbol` as for [`parse_groww`].
pub(crate) fn parse_upstox(content: &str, to_symbol: &dyn Fn(&str) -> String) -> Result<Parsed> {
    parse_stock_export(content, &UPSTOX, to_symbol)
}

// ── CAS (CAMS / KFintech) ──

/// Turns a demat CAS equity's ticker and exchange into a portfolio symbol,
/// or an empty string when there is none.
pub(crate) type DematSymbol<'a> = &'a dyn Fn(&str, Option<&str>) -> String;

/// Portfolio symbol for a mutual-fund scheme: `MF:<AMFI code>`, else
/// `MF:<ISIN>`. Never a Yahoo ticker, so it can't be confused with a stock.
pub(crate) fn mf_symbol(amfi: Option<&str>, isin: Option<&str>) -> Option<String> {
    fn pick(s: Option<&str>) -> Option<&str> {
        s.map(str::trim).filter(|s| !s.is_empty())
    }
    pick(amfi)
        .or_else(|| pick(isin))
        .map(|id| format!("MF:{}", id.to_uppercase()))
}

/// Running average-cost book for one scheme: purchases add units and cost,
/// redemptions remove units at the current average cost. It also keeps the
/// dated transactions, for lot-level import.
#[derive(Debug, Default, Clone)]
struct CostBook {
    units: f64,
    cost: f64,
    txns: Vec<Txn>,
    /// A transaction had units but no usable date or price.
    incomplete: bool,
    /// A redemption was larger than the units the transactions had bought:
    /// the rest came from before the statement period.
    oversold: bool,
}

/// `YYYY-MM-DD` from casparser's ISO dates (or `DD-MMM-YYYY`).
fn iso_date(raw: &str) -> Option<String> {
    let raw = raw.trim();
    chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .or_else(|_| chrono::NaiveDate::parse_from_str(raw, "%d-%b-%Y"))
        .ok()
        .map(|d| d.format("%Y-%m-%d").to_string())
}

impl CostBook {
    /// Apply one transaction. `units` is signed (negative for redemptions
    /// and switch-outs); `amount` is the cash value. Rows without units
    /// (stamp duty, STT, TDS, dividend payouts) only adjust cost when they are
    /// stamp duty, which is part of the purchase cost.
    fn apply(
        &mut self,
        date: Option<&str>,
        kind: &str,
        units: Option<f64>,
        amount: Option<f64>,
        nav: Option<f64>,
    ) {
        let date = date.and_then(iso_date);
        match units {
            Some(u) if u > 0.0 => {
                let value = amount
                    .map(f64::abs)
                    .filter(|a| *a > 0.0)
                    .or_else(|| nav.map(|n| n * u))
                    .unwrap_or(0.0);
                self.units += u;
                self.cost += value;
                match date {
                    Some(date) if value > 0.0 => self.txns.push(Txn {
                        date,
                        qty: u,
                        price: value / u,
                        sell: false,
                    }),
                    _ => self.incomplete = true,
                }
            }
            Some(u) if u < 0.0 => {
                let sold = -u;
                if sold > self.units + 0.002_f64.max(self.units * 1e-4) {
                    self.oversold = true;
                }
                let u = sold.min(self.units);
                if self.units > 0.0 {
                    self.cost -= self.cost / self.units * u;
                }
                self.units -= u;
                if self.units < 1e-6 {
                    self.units = 0.0;
                    self.cost = 0.0;
                }
                let price = amount
                    .map(f64::abs)
                    .filter(|a| *a > 0.0)
                    .map(|a| a / sold)
                    .or(nav)
                    .filter(|p| *p > 0.0);
                match (date, price) {
                    (Some(date), Some(price)) => self.txns.push(Txn {
                        date,
                        qty: sold,
                        price,
                        sell: true,
                    }),
                    _ => self.incomplete = true,
                }
            }
            _ => {
                if kind.to_ascii_uppercase().contains("STAMP")
                    && let Some(a) = amount
                {
                    self.cost += a.abs();
                    // Stamp duty belongs to that day's purchase.
                    if let Some(buy) = self
                        .txns
                        .iter_mut()
                        .rev()
                        .find(|t| !t.sell && Some(&t.date) == date.as_ref())
                    {
                        buy.price += a.abs() / buy.qty;
                    }
                }
            }
        }
    }

    /// The dated transactions, when they explain the whole closing balance.
    fn history_for(&self, closing_units: f64) -> Vec<Txn> {
        if self.incomplete || self.txns.is_empty() || self.avg_for(closing_units).is_none() {
            return Vec::new();
        }
        self.txns.clone()
    }

    /// The dated transactions of a scheme that ended at zero units, when they
    /// cover its whole life: every unit sold was bought in them, so the
    /// sales have a cost. Empty when units bought earlier are missing.
    fn redeemed_history(&self) -> Vec<Txn> {
        if self.incomplete
            || self.oversold
            || self.units > 1e-6
            || !self.txns.iter().any(|t| t.sell)
        {
            return Vec::new();
        }
        self.txns.clone()
    }

    fn avg(&self) -> Option<f64> {
        (self.units > 0.0 && self.cost > 0.0).then(|| self.cost / self.units)
    }

    /// Average cost, but only if the transactions explain the whole closing
    /// balance. A statement that starts with units bought before its period
    /// has no cost for them, and averaging only the later purchases would be
    /// wrong.
    fn avg_for(&self, closing_units: f64) -> Option<f64> {
        let tolerance = 0.002_f64.max(closing_units * 1e-4);
        ((self.units - closing_units).abs() <= tolerance)
            .then(|| self.avg())
            .flatten()
    }
}

/// A scheme whose closing balance is zero. When its transactions cover its
/// whole life, it becomes a row with no units left and the dated buys and
/// sells, so the redemptions are recorded as realized sales for `tax`. When
/// units bought before the statement period are missing, it is skipped with
/// a reason; a scheme with no unit activity at all is ignored.
fn redeemed_scheme(
    out: &mut Parsed,
    book: &CostBook,
    opening_zero: bool,
    what: String,
    symbol: Option<String>,
    isin: Option<String>,
    name: String,
) {
    if !book.txns.iter().any(|t| t.sell) && !book.incomplete && !book.oversold {
        return;
    }
    let history = if opening_zero {
        book.redeemed_history()
    } else {
        Vec::new()
    };
    if history.is_empty() {
        out.skipped.push(Skipped {
            what,
            why: "fully redeemed, but the statement does not cover every unit's purchase (or a \
                  transaction has no date or amount), so the gain cannot be worked out — \
                  import a statement that starts before the first purchase"
                .into(),
        });
        return;
    }
    let Some(symbol) = symbol else {
        out.skipped.push(Skipped {
            what,
            why: "no AMFI code or ISIN".into(),
        });
        return;
    };
    out.rows.push(ParsedRow {
        symbol,
        isin,
        name: Some(name),
        qty: 0.0,
        avg_cost: None,
        unit: "units",
        history,
    });
}

fn json_num(v: Option<&serde_json::Value>) -> Option<f64> {
    match v? {
        serde_json::Value::Number(n) => n.as_f64(),
        serde_json::Value::String(s) => number(s),
        _ => None,
    }
}

fn json_str(v: Option<&serde_json::Value>) -> Option<String> {
    match v? {
        serde_json::Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// casparser JSON (`casparser CAS.pdf -p PASSWORD -o cas.json`).
fn parse_cas_json(content: &str, demat_symbol: DematSymbol) -> Result<Parsed> {
    let doc: serde_json::Value =
        serde_json::from_str(content).context("Not valid JSON — is this casparser output?")?;
    if let Some(accounts) = doc.get("accounts").and_then(|a| a.as_array()) {
        return Ok(parse_demat_accounts(accounts, demat_symbol));
    }
    let Some(folios) = doc.get("folios").and_then(|f| f.as_array()) else {
        bail!(
            "No `folios` or `accounts` in this JSON. Expected casparser output for a CAMS / \
             KFintech / NSDL / CDSL CAS (`casparser CAS.pdf -o cas.json`)."
        );
    };
    let mut out = Parsed::default();
    for folio in folios {
        let folio_no = json_str(folio.get("folio")).unwrap_or_default();
        let schemes = folio
            .get("schemes")
            .and_then(|s| s.as_array())
            .map(Vec::as_slice)
            .unwrap_or_default();
        for scheme in schemes {
            let name = json_str(scheme.get("scheme")).unwrap_or_else(|| "Unknown scheme".into());
            let what = format!("{name} (folio {folio_no})");
            let isin = json_str(scheme.get("isin"));
            let amfi = json_str(scheme.get("amfi"));
            let units = json_num(scheme.get("close"))
                .or_else(|| json_num(scheme.get("close_calculated")))
                .unwrap_or(0.0);
            let mut book = CostBook::default();
            for t in scheme
                .get("transactions")
                .and_then(|t| t.as_array())
                .map(Vec::as_slice)
                .unwrap_or_default()
            {
                book.apply(
                    json_str(t.get("date")).as_deref(),
                    &json_str(t.get("type")).unwrap_or_default(),
                    json_num(t.get("units")),
                    json_num(t.get("amount")),
                    json_num(t.get("nav")),
                );
            }
            let symbol = mf_symbol(amfi.as_deref(), isin.as_deref());
            if units <= 1e-6 {
                // Fully redeemed: its sales still count, if the history is whole.
                let opening_zero = json_num(scheme.get("open")).is_none_or(|o| o <= 1e-6);
                redeemed_scheme(&mut out, &book, opening_zero, what, symbol, isin, name);
                continue;
            }
            let Some(symbol) = symbol else {
                out.skipped.push(Skipped {
                    what,
                    why: "no AMFI code or ISIN".into(),
                });
                continue;
            };
            let valuation = scheme.get("valuation");
            let stated_cost = json_num(valuation.and_then(|v| v.get("cost"))).filter(|c| *c > 0.0);
            // Dated lots when the transactions cover the whole balance; else
            // the statement's cost value; else quantity only (a fund already
            // tracked keeps its cost).
            let avg = stated_cost
                .map(|c| c / units)
                .or_else(|| book.avg_for(units));
            out.rows.push(ParsedRow {
                symbol,
                isin,
                name: Some(name),
                qty: units,
                avg_cost: avg,
                unit: "units",
                history: book.history_for(units),
            });
        }
    }
    Ok(out)
}

/// NSDL / CDSL (demat) CAS from casparser: `accounts[].equities[]` and
/// `accounts[].mutual_funds[]`. Equities carry no purchase cost, so they
/// only update quantities of holdings you already track.
fn parse_demat_accounts(accounts: &[serde_json::Value], demat_symbol: DematSymbol) -> Parsed {
    let mut out = Parsed::default();
    let items = |a: &serde_json::Value, key: &str| {
        a.get(key)
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
    };
    for account in accounts {
        for e in items(account, "equities") {
            let isin = json_str(e.get("isin"));
            let name = json_str(e.get("name"));
            let qty = json_num(e.get("num_shares")).unwrap_or(0.0);
            if qty <= 0.0 {
                continue;
            }
            // casparser back-fills the ticker when it knows it.
            let symbol = json_str(e.get("symbol"))
                .map(|s| demat_symbol(&s, json_str(e.get("exchange")).as_deref()))
                .unwrap_or_default();
            if symbol.is_empty() && isin.is_none() {
                continue;
            }
            out.rows.push(ParsedRow {
                symbol,
                isin,
                name,
                qty,
                avg_cost: None,
                unit: "shares",
                history: Vec::new(),
            });
        }
        for mf in items(account, "mutual_funds") {
            let isin = json_str(mf.get("isin"));
            let amfi = json_str(mf.get("amfi"));
            let units = json_num(mf.get("balance")).unwrap_or(0.0);
            let Some(symbol) = mf_symbol(amfi.as_deref(), isin.as_deref()) else {
                continue;
            };
            if units <= 1e-6 {
                continue;
            }
            let avg = json_num(mf.get("avg_cost"))
                .filter(|c| *c > 0.0)
                .or_else(|| {
                    json_num(mf.get("total_cost"))
                        .filter(|c| *c > 0.0)
                        .map(|c| c / units)
                });
            out.rows.push(ParsedRow {
                symbol,
                isin,
                name: json_str(mf.get("name")),
                qty: units,
                avg_cost: avg,
                unit: "units",
                history: Vec::new(),
            });
        }
    }
    out
}

/// casparser summary CSV (`-s`): one row per scheme with closing units and
/// no cost.
fn parse_cas_summary_csv(lines: &[&str], h: usize, cols: &[String]) -> Parsed {
    let col = |name: &str| cols.iter().position(|c| c == name);
    let (scheme_c, isin_c, amfi_c, close_c, folio_c) = (
        col("scheme"),
        col("isin"),
        col("amfi"),
        col("close"),
        col("folio"),
    );
    let mut out = Parsed::default();
    for line in &lines[h + 1..] {
        let f = parse_csv_row(line);
        let get = |c: Option<usize>| {
            c.and_then(|i| f.get(i))
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let Some(scheme) = get(scheme_c) else {
            continue;
        };
        let units = get(close_c).and_then(|v| number(&v)).unwrap_or(0.0);
        if units <= 1e-6 {
            continue;
        }
        let (isin, amfi) = (get(isin_c), get(amfi_c));
        let Some(symbol) = mf_symbol(amfi.as_deref(), isin.as_deref()) else {
            out.skipped.push(Skipped {
                what: format!("{scheme} (folio {})", get(folio_c).unwrap_or_default()),
                why: "no AMFI code or ISIN".into(),
            });
            continue;
        };
        out.rows.push(ParsedRow {
            symbol,
            isin,
            name: Some(scheme),
            qty: units,
            avg_cost: None,
            unit: "units",
            history: Vec::new(),
        });
    }
    out
}

/// casparser CSV (`casparser CAS.pdf -p PASSWORD -o cas.csv`): one row per
/// transaction; holdings are rebuilt per folio and scheme. The summary
/// layout (`-s`) is accepted too.
fn parse_cas_csv(content: &str) -> Result<Parsed> {
    let lines: Vec<&str> = content
        .lines()
        .map(|l| l.trim_start_matches('\u{feff}'))
        .collect();
    if let Some((h, cols)) = find_header(&lines, &[&["scheme"], &["close"], &["transactions"]]) {
        return Ok(parse_cas_summary_csv(&lines, h, &cols));
    }
    let Some((h, cols)) = find_header(
        &lines,
        &[&["scheme"], &["units"], &["balance"], &["amount"]],
    ) else {
        bail!(
            "Could not detect casparser CSV columns (scheme, isin, amfi, units, balance, amount). \
             Export with `casparser CAS.pdf -o cas.csv`, or use JSON."
        );
    };
    let col = |name: &str| cols.iter().position(|c| c == name);
    let (folio_c, scheme_c, isin_c, amfi_c) =
        (col("folio"), col("scheme"), col("isin"), col("amfi"));
    let date_c = col("date");
    let (units_c, balance_c, amount_c, nav_c, type_c) = (
        col("units"),
        col("balance"),
        col("amount"),
        col("nav"),
        col("type"),
    );

    // Keyed by folio + scheme, in first-seen order.
    let mut order: Vec<(String, String)> = Vec::new();
    let mut books: std::collections::HashMap<
        (String, String),
        (CostBook, Option<f64>, Option<String>, Option<String>),
    > = Default::default();
    for line in &lines[h + 1..] {
        let f = parse_csv_row(line);
        let get = |c: Option<usize>| {
            c.and_then(|i| f.get(i))
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let Some(scheme) = get(scheme_c) else {
            continue;
        };
        let key = (get(folio_c).unwrap_or_default(), scheme);
        let entry = books.entry(key.clone()).or_insert_with(|| {
            order.push(key.clone());
            (CostBook::default(), None, get(isin_c), get(amfi_c))
        });
        let num = |c| get(c).and_then(|v| number(&v));
        entry.0.apply(
            get(date_c).as_deref(),
            &get(type_c).unwrap_or_default(),
            num(units_c),
            num(amount_c),
            num(nav_c),
        );
        if let Some(b) = num(balance_c) {
            entry.1 = Some(b);
        }
    }

    let mut out = Parsed::default();
    for key in order {
        let (book, balance, isin, amfi) = &books[&key];
        let what = format!("{} (folio {})", key.1, key.0);
        let units = balance.unwrap_or(book.units);
        let symbol = mf_symbol(amfi.as_deref(), isin.as_deref());
        if units <= 1e-6 {
            // Fully redeemed: the CSV has no opening balance, but a sale of
            // units the file never bought marks the book as incomplete.
            redeemed_scheme(
                &mut out,
                book,
                true,
                what,
                symbol,
                isin.clone(),
                key.1.clone(),
            );
            continue;
        }
        let Some(symbol) = symbol else {
            out.skipped.push(Skipped {
                what,
                why: "no AMFI code or ISIN".into(),
            });
            continue;
        };
        // Opening units of unknown cost (a period statement): quantity only.
        out.rows.push(ParsedRow {
            symbol,
            isin: isin.clone(),
            name: Some(key.1.clone()),
            qty: units,
            avg_cost: book.avg_for(units),
            unit: "units",
            history: book.history_for(units),
        });
    }
    Ok(out)
}

/// casparser JSON or CSV, by content.
pub(crate) fn parse_cas(content: &str, demat_symbol: DematSymbol) -> Result<Parsed> {
    let trimmed = content.trim_start_matches('\u{feff}').trim_start();
    if trimmed.starts_with("%PDF") {
        bail!(
            "This is the CAS PDF itself. StockWise reads casparser's output: install it \
             (`pip install casparser`), run `casparser CAS.pdf -p <password> -o cas.json`, \
             then `stockwise import cas cas.json`."
        );
    }
    let parsed = if trimmed.starts_with('{') {
        parse_cas_json(trimmed, demat_symbol)?
    } else {
        parse_cas_csv(trimmed)?
    };
    Ok(skip_non_finite(parsed))
}

/// Moves a row with a number that is not finite to `skipped`. Finite amounts
/// can still overflow (`1e306` rupees for a thousandth of a unit is a price
/// of `1e309`), and the portfolio file is JSON, which has no infinity: the
/// price would be saved as `null` and the portfolio would no longer load.
fn skip_non_finite(mut parsed: Parsed) -> Parsed {
    let finite = |r: &ParsedRow| {
        r.qty.is_finite()
            && r.avg_cost.is_none_or(f64::is_finite)
            && r.history
                .iter()
                .all(|t| t.qty.is_finite() && t.price.is_finite())
    };
    let (rows, out_of_range): (Vec<_>, Vec<_>) = parsed.rows.into_iter().partition(finite);
    parsed.rows = rows;
    parsed
        .skipped
        .extend(out_of_range.into_iter().map(|r| Skipped {
            what: r.name.or(r.isin).unwrap_or(r.symbol),
            why: "a unit count, amount or price in the file is out of range".into(),
        }));
    parsed
}

// ── CSV ──

pub(crate) fn parse_csv_header(header: &str) -> Vec<String> {
    parse_csv_row(header)
        .iter()
        .map(|s| s.trim().trim_matches('"').to_lowercase())
        .collect()
}

pub(crate) fn parse_csv_row(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    for ch in line.chars() {
        match ch {
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => {
                fields.push(current.clone());
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    fields.push(current);
    fields
}

/// Like [`find_col`] but the column name must match exactly, for short
/// names such as "date" or "type" that would match too much as substrings.
pub(crate) fn find_col_exact(cols: &[String], names: &[&str]) -> Option<usize> {
    names
        .iter()
        .find_map(|name| cols.iter().position(|c| c == name))
}

pub(crate) fn find_col(cols: &[String], names: &[&str]) -> Option<usize> {
    for name in names {
        if let Some(i) = cols.iter().position(|c| c.contains(name)) {
            return Some(i);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_in_indian_exports() {
        assert_eq!(number("1,234.50"), Some(1234.5));
        assert_eq!(number("₹ 2,00,000"), Some(200000.0));
        assert_eq!(number("\"12\""), Some(12.0));
        assert_eq!(number("(5.5)"), Some(-5.5));
        assert_eq!(number("-"), None);
        assert_eq!(number(""), None);
    }

    #[test]
    fn isin_shape() {
        assert!(is_isin("INE002A01018"));
        assert!(is_isin("INF179K01UT0"));
        assert!(!is_isin("RELIANCE"));
        assert!(!is_isin("ine002a01018"));
    }

    #[test]
    fn is_isin_does_not_panic_on_non_ascii_cells() {
        // 12 bytes, but byte 2 is inside `₹`: a byte slice would panic.
        assert_eq!("₹12,34,567".len(), 12);
        assert!(!is_isin("₹12,34,567"));
        assert!(!is_isin("ÉÉ123456789"));
        assert!(!is_isin("IN\u{e9}002A01018"));
        assert!(!is_isin(""));
    }

    #[test]
    fn cost_book_average_cost_method() {
        let mut b = CostBook::default();
        b.apply(
            Some("2024-01-02"),
            "PURCHASE",
            Some(10.0),
            Some(1000.0),
            Some(100.0),
        );
        b.apply(
            Some("2024-02-02"),
            "PURCHASE_SIP",
            Some(10.0),
            Some(2000.0),
            Some(200.0),
        );
        b.apply(Some("2024-02-02"), "STAMP_DUTY_TAX", None, Some(0.15), None);
        // avg = 3000.15 / 20; selling 5 keeps the average.
        b.apply(
            Some("2024-03-01"),
            "REDEMPTION",
            Some(-5.0),
            Some(-1250.0),
            Some(250.0),
        );
        assert!((b.units - 15.0).abs() < 1e-9);
        assert!((b.avg().unwrap() - 3000.15 / 20.0).abs() < 1e-9);
        // Stamp duty lands on that day's purchase lot.
        assert!((b.txns[1].price - 2000.15 / 10.0).abs() < 1e-9);
        assert_eq!(b.history_for(15.0).len(), 3);
        assert!(b.history_for(16.0).is_empty());
        b.apply(
            Some("2024-04-01"),
            "REDEMPTION",
            Some(-15.0),
            Some(-4000.0),
            Some(266.0),
        );
        assert_eq!(b.avg(), None);
    }

    #[test]
    fn mf_symbols_prefer_amfi_code() {
        assert_eq!(
            mf_symbol(Some("118955"), Some("INF179K01UT0")).as_deref(),
            Some("MF:118955")
        );
        assert_eq!(
            mf_symbol(None, Some("inf179k01ut0")).as_deref(),
            Some("MF:INF179K01UT0")
        );
        assert_eq!(mf_symbol(Some(" "), None), None);
    }

    #[test]
    fn a_cas_whose_numbers_overflow_skips_the_scheme() {
        // Each of these was imported with an infinite price, which
        // portfolio.json saved as `null`: the portfolio then failed to load.
        // 1e306 for 0.001 units is a price of 1e309; 1e308 for half a unit
        // is an average cost of 2e308. Both are past f64::MAX.
        let cams_json = r#"{"folios":[{"folio":"1","schemes":[{"scheme":"X Fund","amfi":"1",
            "isin":"INF000000001","open":"0","close":"0.001","transactions":[{"date":"2024-05-01",
            "amount":"1e306","units":"0.001","nav":"1","type":"PURCHASE"}]}]}]}"#;
        let cams_csv = "folio,scheme,isin,amfi,date,amount,units,nav,balance,type\n\
            1,X Fund,INF000000001,1,2024-05-01,1e306,0.001,1,0.001,PURCHASE\n";
        let demat = r#"{"accounts":[{"mutual_funds":[{"isin":"INF000000001","amfi":"1",
            "name":"X Fund","balance":"0.5","total_cost":"1e308"}]}]}"#;
        for text in [cams_json, cams_csv, demat] {
            let p = parse_cas(text, &|s, _| s.to_string()).unwrap();
            assert!(p.rows.is_empty(), "{:?}", p.rows);
            assert_eq!(p.skipped.len(), 1, "{:?}", p.skipped);
            assert_eq!(p.skipped[0].what, "X Fund");
            assert!(p.skipped[0].why.contains("out of range"), "{:?}", p.skipped);
        }
    }
}
