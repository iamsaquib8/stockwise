//! Company figures from a CSV file of the user, for companies that no free source covers.
//!
//! They are user data, so they are in the data folder and not in the cache. A share with figures of its own never gets
//! any from elsewhere, so that two sources are not mixed.

use super::DIVIDENDS;
use crate::cli::error::bail_invalid;
use crate::cli::holdings::{FileRow, file_rows};
use crate::cli::{OutputFormat, account, csv_escape, symbols};
use anyhow::{Context, Result};
use chrono::NaiveDate;
use rust_decimal::Decimal;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use stockwise_engine::{Item, Origin, ShareFigures, TomlStrategySpec};
use stockwise_types::{InstrumentId, private_fs};

const FORMAT: u32 = 1;
/// The columns with figures, as the rules call them.
const FIGURES: [&str; 7] = [
    "revenue_growth",
    "earnings_growth",
    "roe",
    "debt_to_equity",
    "market_cap",
    "earnings_yield",
    "book_yield",
];
const SYMBOL: &str = "symbol";
const PUBLISHED: &str = "published";
const PERIOD_END: &str = "period_end";
const KIND: &str = "kind";
const INDUSTRY: &str = "industry";

/// One line of a file: what was known of a company once it was published.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(in crate::cli) struct Entry {
    pub published: NaiveDate,
    pub period_end: Option<NaiveDate>,
    /// The name of the file.
    pub source: String,
    /// By the names that the rules use. What the file leaves empty is not here.
    pub figures: BTreeMap<String, f64>,
}

/// What the user loaded for one symbol.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(in crate::cli) struct Share {
    pub fund: bool,
    pub industry: Option<String>,
    pub entries: Vec<Entry>,
}

/// All figures of the user.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(in crate::cli) struct Own {
    format: u32,
    shares: BTreeMap<InstrumentId, Share>,
}

impl Default for Own {
    fn default() -> Self {
        Self {
            format: FORMAT,
            shares: BTreeMap::new(),
        }
    }
}

/// Where they are.
pub(in crate::cli) fn path() -> PathBuf {
    account::shared("figures.json")
}

impl Own {
    /// What the user loaded, for a command that runs `specs`. Nothing is read when none of them looks at a company, so
    /// that a damaged file stops only what needs it.
    pub(in crate::cli) fn needed_by<'a>(
        specs: impl IntoIterator<Item = &'a TomlStrategySpec>,
    ) -> Result<Self> {
        Self::needed_at(&path(), specs)
    }

    fn needed_at<'a>(
        path: &Path,
        specs: impl IntoIterator<Item = &'a TomlStrategySpec>,
    ) -> Result<Self> {
        for spec in specs {
            if spec.figure_names()?.iter().any(|name| *name != DIVIDENDS) {
                return Self::open(path);
            }
        }
        Ok(Self::default())
    }

    fn open(path: &Path) -> Result<Self> {
        let text = match std::fs::read(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).with_context(|| format!("cannot read `{}`", path.display())),
        };
        let damaged = |err: serde_json::Error| {
            anyhow::anyhow!(
                "`{}` is damaged ({err}); delete it and import your files again",
                path.display()
            )
        };
        let found: serde_json::Value = serde_json::from_slice(&text).map_err(damaged)?;
        if let Some(format) = found["format"].as_u64() {
            if format > u64::from(FORMAT) {
                bail_invalid!(
                    "`{}` was saved by a newer version; update stockwise",
                    path.display()
                );
            }
            if format == 0 {
                bail_invalid!(
                    "`{}` is damaged (invalid format version 0); delete it and import your files again",
                    path.display()
                );
            }
        }
        serde_json::from_value(found).map_err(damaged)
    }

    fn save(&self, path: &Path) -> Result<()> {
        let text = serde_json::to_vec_pretty(self)?;
        let new = path.with_extension(format!("{}.tmp", std::process::id()));
        let saved = (path.parent().map_or(Ok(()), private_fs::create_dir_all))
            .and_then(|()| private_fs::write(&new, &text))
            .and_then(|()| std::fs::File::open(&new)?.sync_all())
            .and_then(|()| std::fs::rename(&new, path));
        if saved.is_err() {
            let _ = std::fs::remove_file(&new);
        }
        saved.with_context(|| format!("cannot save `{}`", path.display()))
    }

    pub(super) fn of(&self, id: &InstrumentId) -> Option<&Share> {
        self.shares.get(id)
    }

    /// Add the lines of a file. One for the same symbol and day takes the place of the old one.
    fn add(&mut self, lines: Vec<Line>) {
        for line in lines {
            let share = self.shares.entry(line.id.canonical()).or_default();
            share.fund = line.fund;
            if line.industry.is_some() {
                share.industry = line.industry;
            }
            if line.fund {
                share.entries.clear();
            } else {
                share
                    .entries
                    .retain(|old| old.published != line.entry.published);
                share.entries.push(line.entry);
            }
            share.entries.sort_by_key(|entry| entry.published);
        }
    }
}

impl Share {
    /// Give `known` everything that the user loaded.
    pub(super) fn tell(&self, known: &mut ShareFigures) {
        if self.fund {
            known.set_fund();
            return;
        }
        for entry in &self.entries {
            let origin = Arc::new(Origin {
                source: entry.source.clone(),
                period_end: entry.period_end,
                published: entry.published,
            });
            // A figure that a later line leaves out is missing from then on.
            for name in FIGURES {
                if let Some(item) = Item::named(name) {
                    let value = entry.figures.get(name).copied().and_then(Decimal::from_f64);
                    known.add(item, value, &origin);
                }
            }
        }
    }
}

/// One line of a file that can be used.
#[derive(Debug)]
struct Line {
    id: InstrumentId,
    fund: bool,
    industry: Option<String>,
    entry: Entry,
}

/// What a file has.
struct Read {
    lines: Vec<Line>,
    /// Columns that StockWise does not use.
    unused: Vec<String>,
    /// Whether the days of publication are in it.
    dated: bool,
}

/// Read the `rows` of the file `source`. Without a day of publication a line counts from `today` on.
fn read(rows: &[FileRow], source: &str, today: NaiveDate) -> Result<Read> {
    let mut rows = rows
        .iter()
        .filter(|row| row.cells.iter().any(|cell| !cell.trim().is_empty()));
    let Some(head) = rows.next() else {
        bail_invalid!("`{source}` is empty");
    };
    let names: Vec<String> = (0..head.cells.len())
        .map(|n| head.cell(n).to_ascii_lowercase())
        .collect();
    let others = [SYMBOL, PUBLISHED, PERIOD_END, KIND, INDUSTRY];
    let is_known = |name: &str| FIGURES.contains(&name) || others.contains(&name);
    let column = |name: &str| names.iter().position(|n| n == name);
    if let Some(twice) =
        (names.iter().enumerate()).find(|(n, name)| is_known(name) && column(name) != Some(*n))
    {
        bail_invalid!("`{source}` has two columns `{}`", twice.1);
    }
    let Some(symbol) = column(SYMBOL) else {
        bail_invalid!(
            "`{source}` needs a column `symbol` and at least one of: {}",
            FIGURES.join(", ")
        );
    };
    if !FIGURES.iter().any(|name| column(name).is_some()) && column(KIND).is_none() {
        bail_invalid!(
            "`{source}` has no column with a figure; use one of: {}",
            FIGURES.join(", ")
        );
    }
    let has_published = column(PUBLISHED).is_some();
    let (mut lines, mut mistakes) = (Vec::new(), Vec::new());
    for row in rows {
        let cell = |name: &str| column(name).map_or("", |n| row.cell(n));
        match line(row.cell(symbol), &cell, source, today, has_published) {
            Ok(line) => lines.push(line),
            Err(why) => mistakes.push(format!("line {}: {why:#}", row.number)),
        }
    }
    let mut seen = BTreeMap::new();
    for line in &lines {
        let key = (line.id.canonical(), line.entry.published);
        if seen.insert(key, ()).is_some() {
            mistakes.push(format!(
                "{} is there twice for {}",
                line.id.symbol(),
                line.entry.published
            ));
        }
    }
    match mistakes.len() {
        0 if lines.is_empty() => bail_invalid!("`{source}` has no line with a symbol"),
        0 => Ok(Read {
            lines,
            unused: names
                .iter()
                .filter(|n| !n.is_empty() && !is_known(n))
                .cloned()
                .collect(),
            dated: column(PUBLISHED).is_some(),
        }),
        n => {
            let shown: Vec<String> = mistakes.into_iter().take(5).collect();
            let more = if n > 5 {
                format!("; and {} more", n - 5)
            } else {
                String::new()
            };
            bail_invalid!(
                "nothing of `{source}` was loaded: {}{more}",
                shown.join("; ")
            )
        }
    }
}

fn line<'a>(
    symbol: &str,
    cell: &dyn Fn(&str) -> &'a str,
    source: &str,
    today: NaiveDate,
    has_published: bool,
) -> Result<Line> {
    if symbol.is_empty() {
        bail_invalid!("there is no symbol");
    }
    let day = |name: &str| -> Result<Option<NaiveDate>> {
        match cell(name) {
            "" => Ok(None),
            text => match text.parse() {
                Ok(day) => Ok(Some(day)),
                Err(_) => bail_invalid!("`{name}` has to be a day such as 2026-11-03"),
            },
        }
    };
    let fund = match cell(KIND).to_ascii_lowercase().as_str() {
        "" | "company" | "share" => false,
        "fund" | "etf" => true,
        _ => bail_invalid!("`kind` has to be `company` or `fund`"),
    };
    let published = match day(PUBLISHED)? {
        Some(day) => day,
        None if has_published && !fund => bail_invalid!("`published` is missing"),
        None => today,
    };
    let period_end = day(PERIOD_END)?;
    if published > today {
        bail_invalid!("`published` is in the future");
    }
    if period_end.is_some_and(|end| end > published) {
        bail_invalid!("the period ends after the day on which its figures were published");
    }
    let mut figures = BTreeMap::new();
    for name in FIGURES {
        if let Some(value) = number(cell(name)).with_context(|| format!("`{name}`"))? {
            figures.insert(name.to_string(), value);
        }
    }
    Ok(Line {
        id: symbols::parse(symbol)?,
        fund,
        industry: Some(cell(INDUSTRY))
            .filter(|text| !text.is_empty())
            .map(String::from),
        entry: Entry {
            published,
            period_end,
            source: source.into(),
            figures,
        },
    })
}

/// A number such as `0.15` or `15%`. `None` for an empty cell and for the signs that stand for one.
fn number(text: &str) -> Result<Option<f64>> {
    if matches!(
        text.to_ascii_lowercase().as_str(),
        "" | "-" | "n/a" | "na" | "null"
    ) {
        return Ok(None);
    }
    let (digits, percent) = match text.strip_suffix('%') {
        Some(digits) => (digits.trim(), true),
        None => (text, false),
    };
    let Ok(value) = Decimal::from_str(digits) else {
        bail_invalid!("has to be a number such as 0.15 or 15%, without commas");
    };
    let value = if percent {
        value / Decimal::ONE_HUNDRED
    } else {
        value
    };
    Ok(value.to_f64())
}

/// `screen figures import`.
pub(in crate::cli) fn import(
    file: &Path,
    replace: bool,
    today: NaiveDate,
    format: OutputFormat,
) -> Result<()> {
    let source = file
        .file_name()
        .unwrap_or(file.as_os_str())
        .to_string_lossy()
        .into_owned();
    let found = read(&file_rows(file)?, &source, today)?;
    let path = path();
    let mut own = if replace {
        Own::default()
    } else {
        Own::open(&path)?
    };
    let (count, dated) = (found.lines.len(), found.dated);
    own.add(found.lines);
    own.save(&path)?;
    match format {
        OutputFormat::Json => {
            let out = json!({ "lines": count, "symbols": own.shares.len(), "dated": dated, "unused_columns": found.unused, "path": path });
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        OutputFormat::Csv => println!("lines,symbols,dated\n{count},{},{dated}", own.shares.len()),
        OutputFormat::Human => {
            println!(
                "Loaded {count} lines from {source}. Figures of {} symbols are saved.",
                own.shares.len()
            );
            if !found.unused.is_empty() {
                println!("Columns that are not used: {}", found.unused.join(", "));
            }
        }
    }
    if !dated {
        eprintln!(
            "note: the file has no column `published`, so its figures count from tomorrow on, and no backtest of earlier \
             days knows them"
        );
    }
    Ok(())
}

/// A line for each day of a share, and one for a fund, which has no days.
fn csv(own: &Own) -> String {
    let mut out = format!(
        "symbol,fund,industry,published,period_end,source,{}\n",
        FIGURES.join(",")
    );
    for (id, share) in &own.shares {
        let mut line = |entry: Option<&Entry>| {
            let day = |day: Option<NaiveDate>| day.map_or_else(String::new, |day| day.to_string());
            let figures = FIGURES.map(|name| {
                let value = entry.and_then(|entry| entry.figures.get(name));
                value.map_or_else(String::new, f64::to_string)
            });
            let cells = [
                csv_escape(&id.to_string()),
                share.fund.to_string(),
                csv_escape(share.industry.as_deref().unwrap_or_default()),
                day(entry.map(|entry| entry.published)),
                day(entry.and_then(|entry| entry.period_end)),
                csv_escape(entry.map_or("", |entry| &entry.source)),
                figures.join(","),
            ];
            out.push_str(&format!("{}\n", cells.join(",")));
        };
        if share.entries.is_empty() {
            line(None);
        }
        share.entries.iter().for_each(|entry| line(Some(entry)));
    }
    out
}

/// `screen figures list`.
pub(in crate::cli) fn list(format: OutputFormat) -> Result<()> {
    let own = Own::open(&path())?;
    let newest = |share: &Share| share.entries.last().cloned();
    match format {
        OutputFormat::Json => {
            let rows = own.shares.iter().map(|(id, share)| {
                json!({ "symbol": id.to_string(), "fund": share.fund, "industry": share.industry, "entries": share.entries })
            });
            let out = json!({ "symbols": rows.collect::<Vec<_>>() });
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        OutputFormat::Csv => print!("{}", csv(&own)),
        OutputFormat::Human if own.shares.is_empty() => println!(
            "You have loaded no company figures. `stockwise screen figures import my-figures.csv` loads a file."
        ),
        OutputFormat::Human => {
            for (id, share) in &own.shares {
                let name = crate::cli::report::short(&id.to_string());
                match newest(share) {
                    Some(entry) => println!(
                        "{name}: {} figures of {} from {} (days: {})",
                        entry.figures.len(),
                        entry.published,
                        entry.source,
                        share.entries.len()
                    ),
                    None => println!("{name}: a fund"),
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "own_tests.rs"]
mod tests;
