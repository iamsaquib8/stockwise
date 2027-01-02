//! Company figures from a CSV file of the user, for companies that no free source covers.
//!
//! They are user data, so they are in the data folder and not in the cache. A share with figures of its own never gets
//! any from elsewhere, so that two sources are not mixed.

use super::DIVIDENDS;
use crate::cli::error::bail_invalid;
use crate::cli::holdings::{FileRow, file_rows};
use crate::cli::run_days::open_lock;
use crate::cli::{OutputFormat, account, csv_escape, symbols};
use anyhow::{Context, Result};
use chrono::NaiveDate;
use rust_decimal::Decimal;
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
const FIGURES: [&str; 8] = [
    "revenue_growth",
    "earnings_growth",
    "roe",
    "roce",
    "debt_to_equity",
    "market_cap",
    "earnings_yield",
    "book_yield",
];
/// Those that are parts of one, where a service can write 18 for 18%. A `debt_to_equity` of 2 is usual, so it is not here.
const PARTS: [&str; 5] = [
    "revenue_growth",
    "earnings_growth",
    "roe",
    "roce",
    "earnings_yield",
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
    /// Whether the file called it a fund, which has no figures, from that day on.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fund: bool,
    /// By the names that the rules use. What the file leaves empty is not here.
    pub figures: BTreeMap<String, Decimal>,
}

/// What the user loaded for one symbol.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(in crate::cli) struct Share {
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
            // Windows refuses this for a file that is open for reading only.
            .and_then(|()| std::fs::File::options().write(true).open(&new)?.sync_all())
            .and_then(|()| std::fs::rename(&new, path));
        if saved.is_err() {
            let _ = std::fs::remove_file(&new);
        }
        saved.with_context(|| format!("cannot save `{}`", path.display()))
    }

    /// Open the user's company figures file for read-only inspection (e.g. IPO peer matching).
    #[cfg(feature = "personal")]
    pub(in crate::cli) fn load_all() -> Result<Self> {
        Self::open(&path())
    }

    /// Read-only view of all shares loaded in `figures.json`.
    #[cfg(feature = "personal")]
    pub(in crate::cli) fn shares(&self) -> &BTreeMap<InstrumentId, Share> {
        &self.shares
    }

    pub(super) fn of(&self, id: &InstrumentId) -> Option<&Share> {
        self.shares.get(id)
    }

    /// Add the lines of a file. One for the same symbol and day takes the place of the old one.
    fn add(&mut self, lines: Vec<Line>) {
        for line in lines {
            let share = self.shares.entry(line.id.canonical()).or_default();
            if line.industry.is_some() {
                share.industry = line.industry;
            }
            share
                .entries
                .retain(|old| old.published != line.entry.published);
            share.entries.push(line.entry);
            share.entries.sort_by_key(|entry| entry.published);
        }
    }
}

impl Share {
    /// Whether every line calls it a fund. Otherwise it has the figures of its days as a company.
    pub(super) fn is_fund(&self) -> bool {
        !self.entries.is_empty() && self.entries.iter().all(|entry| entry.fund)
    }

    /// Give `known` everything that the user loaded.
    pub(super) fn tell(&self, known: &mut ShareFigures) {
        if self.is_fund() {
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
                    let value = entry.figures.get(name).copied();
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
    /// What looks like a mistake and is loaded all the same.
    notes: Vec<String>,
}

/// The values of one column without a percent sign, to see whether they are percents.
#[derive(Default)]
struct Plain {
    count: usize,
    /// Those above 1 or below -1.
    large: usize,
    /// The line of the first of these, and its value.
    first: Option<(usize, Decimal)>,
}

impl Plain {
    fn add(&mut self, line: usize, value: Decimal) {
        self.count += 1;
        if value.abs() > Decimal::ONE {
            self.large += 1;
            self.first.get_or_insert((line, value));
        }
    }

    /// What to say when at least half of the values are so large. Growth of more than 100% exists, so it is no mistake for sure.
    fn note(&self, name: &str) -> Option<String> {
        let (line, value) = self.first.filter(|_| self.large * 2 >= self.count)?;
        let part = value.checked_div(Decimal::ONE_HUNDRED)?.normalize();
        let percent = value.checked_mul(Decimal::ONE_HUNDRED)?.normalize();
        Some(format!(
            "line {line}: `{name}` {value} means {percent}%. If the column has percents, write {value}% or {part} and load the \
             file again"
        ))
    }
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
    let mut plain: [Plain; PARTS.len()] = Default::default();
    for row in rows {
        // A number such as 1,000,000 would be read as 1.
        if (names.len()..row.cells.len()).any(|n| !row.cell(n).is_empty()) {
            mistakes.push(format!(
                "line {}: it has more cells than the first line; write numbers without commas",
                row.number
            ));
            continue;
        }
        let cell = |name: &str| column(name).map_or("", |n| row.cell(n));
        match line(row.cell(symbol), &cell, source, today, has_published) {
            Ok(line) => {
                for (name, plain) in PARTS.iter().zip(&mut plain) {
                    let value = line.entry.figures.get(*name);
                    if let Some(value) = value.filter(|_| !cell(name).ends_with('%')) {
                        plain.add(row.number, *value);
                    }
                }
                lines.push(line);
            }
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
            dated: has_published,
            notes: (PARTS.iter().zip(&plain))
                .filter_map(|(name, plain)| plain.note(name))
                .collect(),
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
        industry: Some(cell(INDUSTRY))
            .filter(|text| !text.is_empty())
            .map(String::from),
        entry: Entry {
            published,
            period_end,
            source: source.into(),
            fund,
            figures: if fund { BTreeMap::new() } else { figures },
        },
    })
}

/// A number such as `0.15` or `15%`. `None` for an empty cell and for the signs that stand for one.
fn number(text: &str) -> Result<Option<Decimal>> {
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
    Ok(Some(value.normalize()))
}

/// Add `lines` to the file at `path`, or put them in its place. One program at a time, so that none loses what another
/// one adds.
fn add_to(path: &Path, replace: bool, lines: Vec<Line>) -> Result<Own> {
    let cannot = || format!("cannot save `{}`", path.display());
    (path.parent().map_or(Ok(()), private_fs::create_dir_all)).with_context(cannot)?;
    let lock = open_lock(&path.with_extension("writing.lock")).with_context(cannot)?;
    lock.lock().with_context(cannot)?;
    let mut own = if replace {
        Own::default()
    } else {
        Own::open(path)?
    };
    own.add(lines);
    own.save(path)?;
    Ok(own)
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
    let (count, dated) = (found.lines.len(), found.dated);
    let own = add_to(&path, replace, found.lines)?;
    match format {
        OutputFormat::Json => {
            let out = json!({ "lines": count, "symbols": own.shares.len(), "dated": dated, "unused_columns": found.unused, "notes": found.notes, "path": path });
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
    for note in &found.notes {
        eprintln!("note: {note}");
    }
    if !dated {
        eprintln!(
            "note: the file has no column `published`, so its figures count from tomorrow on, and no backtest of earlier \
             days knows them"
        );
    }
    Ok(())
}

/// A line for each day of a symbol.
fn csv(own: &Own) -> String {
    let mut out = format!(
        "symbol,fund,industry,published,period_end,source,{}\n",
        FIGURES.join(",")
    );
    for (id, share) in &own.shares {
        for entry in &share.entries {
            let figures = FIGURES.map(|name| {
                let value = entry.figures.get(name);
                value.map_or_else(String::new, Decimal::to_string)
            });
            let end = entry.period_end;
            let cells = [
                csv_escape(&id.to_string()),
                entry.fund.to_string(),
                csv_escape(share.industry.as_deref().unwrap_or_default()),
                entry.published.to_string(),
                end.map_or_else(String::new, |day| day.to_string()),
                csv_escape(&entry.source),
                figures.join(","),
            ];
            out.push_str(&format!("{}\n", cells.join(",")));
        }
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
                json!({ "symbol": id.to_string(), "fund": share.is_fund(), "industry": share.industry, "entries": share.entries })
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
                    Some(entry) if !entry.fund => println!(
                        "{name}: {} figures of {} from {} (days: {})",
                        entry.figures.len(),
                        entry.published,
                        entry.source,
                        share.entries.len()
                    ),
                    _ => println!("{name}: a fund"),
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "own_tests.rs"]
mod tests;
