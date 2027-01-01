//! `signal list`: the saved signals.

use super::output::{csv_line, price, wrapped};
use super::prices::day_text;
use crate::cli::OutputFormat;
use crate::cli::report::short;
use anyhow::Result;
use chrono::{DateTime, SecondsFormat};
use serde_json::{Value, json};
use stockwise_engine::{Answer, LogEntry};
use stockwise_types::InstrumentId;

/// Which saved signals to show.
pub(super) struct Wanted {
    /// Empty for all shares.
    pub ids: Vec<InstrumentId>,
    /// The rule, or `None` for all.
    pub settings_hash: Option<String>,
    /// Also HOLD and OUT.
    pub all: bool,
}

impl Wanted {
    pub(super) fn fits(&self, entry: &LogEntry) -> bool {
        (self.ids.is_empty() || self.ids.contains(&entry.instrument))
            && (self.settings_hash.as_ref()).is_none_or(|hash| *hash == entry.settings_hash)
    }

    /// The signals to show, and how many more there are with HOLD or OUT.
    fn of<'a>(&self, saved: &'a [LogEntry]) -> (Vec<&'a LogEntry>, usize) {
        let (shown, left): (Vec<_>, Vec<_>) = saved
            .iter()
            .filter(|entry| self.fits(entry))
            .partition(|entry| self.all || matches!(entry.answer, Answer::Enter | Answer::Exit));
        (shown, left.len())
    }
}

/// Print those of `saved`, which has the newest first, that are `wanted`.
pub(super) fn emit(saved: &[LogEntry], wanted: &Wanted, format: OutputFormat) -> Result<()> {
    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&json(saved, wanted))?);
        }
        OutputFormat::Csv => print!("{}", csv(saved, wanted)),
        OutputFormat::Human => print!("{}", human(saved, wanted)),
    }
    Ok(())
}

/// What the rules of `saved` are called, by the hash of their settings, oldest first. A rule that was
/// changed under the same name gets a number, which stays the same when others are added.
pub(in crate::cli) struct Rules<'a>(Vec<(&'a str, String, &'a str)>);

impl<'a> Rules<'a> {
    pub(in crate::cli) fn of(saved: &'a [LogEntry]) -> Self {
        let mut rules: Vec<(&str, &str, String, &str)> = Vec::new();
        // Not by the trading day: markets differ in it, and a number must not change later.
        let mut by_time: Vec<&LogEntry> = saved.iter().rev().collect();
        by_time.sort_by_key(|entry| entry.made_at_ns);
        for entry in by_time {
            if rules.iter().any(|(hash, ..)| *hash == entry.settings_hash) {
                continue;
            }
            // Line breaks and other control characters count as spaces.
            let words = entry
                .strategy
                .split(|c: char| c.is_whitespace() || c.is_control());
            let words: Vec<&str> = words.filter(|word| !word.is_empty()).collect();
            let mut label = words.join(" ");
            let same = rules.iter().filter(|(_, name, ..)| *name == entry.strategy);
            match same.count() {
                0 => {}
                n => label.push_str(&format!(" #{}", n + 1)),
            }
            // The first word is the kind. For a file that is not what the user calls it.
            let settings = entry.settings.split_once(' ');
            let settings = settings.map_or(entry.settings.as_str(), |(_, rest)| rest);
            rules.push((&entry.settings_hash, &entry.strategy, label, settings));
        }
        let rules = rules.into_iter();
        Self(
            rules
                .map(|(hash, _, label, text)| (hash, label, text))
                .collect(),
        )
    }

    /// The name and the settings of the rule of `entry`.
    pub(in crate::cli) fn title(&self, entry: &LogEntry) -> String {
        let rule = self
            .0
            .iter()
            .find(|(hash, ..)| *hash == entry.settings_hash);
        rule.map_or_else(String::new, |(_, label, text)| format!("{label} {text}"))
    }

    fn label(&self, entry: &LogEntry) -> &str {
        let rule = self
            .0
            .iter()
            .find(|(hash, ..)| *hash == entry.settings_hash);
        rule.map_or("", |(_, label, _)| label)
    }
}

/// What to say when none of `saved` is `wanted`.
pub(super) fn nothing(saved: &[LogEntry], wanted: &Wanted) -> Option<String> {
    if saved.is_empty() {
        return Some(
            "No signals are saved yet. This makes and saves the first one:\n\n  \
             stockwise signal check sma-cross --symbols AAPL\n"
                .into(),
        );
    }
    if !saved.iter().any(|entry| wanted.fits(entry)) {
        let mut text = "No saved signal fits.".to_string();
        if wanted.settings_hash.is_some() {
            text.push_str(
                " A rule with a changed setting is another rule: without `--strategy` you see all of them.",
            );
        }
        return Some(wrapped("", &text));
    }
    None
}

pub(super) fn human(saved: &[LogEntry], wanted: &Wanted) -> String {
    if let Some(text) = nothing(saved, wanted) {
        return text;
    }
    let (shown, left) = wanted.of(saved);
    let mut out = String::new();
    if shown.is_empty() {
        out.push_str("No ENTER or EXIT is saved.\n");
    } else {
        let rules = Rules::of(saved);
        let head = ["DAY", "SHARE", "SIGNAL", "CLOSE", "SAVED (UTC)", "RULE"];
        let mut lines = vec![head.map(String::from)];
        lines.extend(shown.iter().map(|entry| cells(entry, &rules)));
        let widths = [0, 1, 2, 3, 4].map(|column: usize| {
            let lengths = lines.iter().map(|cells| cells[column].chars().count());
            lengths.max().unwrap_or(0)
        });
        for cells in &lines {
            for (cell, width) in cells.iter().zip(widths) {
                out.push_str(&format!("  {cell:<width$}"));
            }
            out.push_str(&format!("  {}\n", cells[5]));
        }
        out.push('\n');
        for (hash, label, settings) in &rules.0 {
            if shown.iter().any(|entry| entry.settings_hash == *hash) {
                out.push_str(&wrapped(&format!("  {label}: "), settings));
            }
        }
    }
    match left {
        0 => {}
        1 => out.push_str("  Not shown: 1 check that said HOLD or OUT. `--all` shows it.\n"),
        n => out.push_str(&format!(
            "  Not shown: {n} checks that said HOLD or OUT. `--all` shows them.\n"
        )),
    }
    if !shown.is_empty() {
        out.push_str("  Output of rules you chose. Not advice.\n");
    }
    out
}

fn cells(entry: &LogEntry, rules: &Rules<'_>) -> [String; 6] {
    let mut signal = entry.answer.word().to_string();
    if matches!(entry.answer, Answer::Enter | Answer::Exit)
        && let Some(since) = entry.since.filter(|since| *since < entry.day)
    {
        signal.push_str(&format!(", waits since {}", since.format("%-d %b")));
    }
    let mut close = format!("{} {}", price(entry.close), entry.currency.code());
    if !entry.official_close {
        close.push_str(" (not official)");
    }
    let made = DateTime::from_timestamp_nanos(entry.made_at_ns);
    [
        day_text(entry.day),
        short(&entry.instrument.to_string()),
        signal,
        close,
        made.format("%-d %b %Y %H:%M").to_string(),
        rules.label(entry).to_string(),
    ]
}

pub(super) fn json(saved: &[LogEntry], wanted: &Wanted) -> Value {
    let (shown, left) = wanted.of(saved);
    let signals = shown.into_iter().map(|entry| {
        let fields = KEYS.map(String::from).into_iter().zip(values(entry));
        fields.collect()
    });
    json!({ "signals": signals.collect::<Vec<Value>>(), "not_shown": left })
}

/// The keys of a signal in JSON, which are the columns in CSV.
const KEYS: [&str; 13] = [
    "day",
    "symbol",
    "signal",
    "since",
    "close",
    "currency",
    "official_close",
    "source",
    "made_at",
    "strategy",
    "settings",
    "settings_hash",
    "version",
];

fn values(entry: &LogEntry) -> [Value; 13] {
    let made = DateTime::from_timestamp_nanos(entry.made_at_ns);
    [
        json!(entry.day),
        json!(entry.instrument),
        json!(entry.answer.key()),
        json!(entry.since),
        json!(price(entry.close)),
        json!(entry.currency.code()),
        json!(entry.official_close),
        json!(entry.source),
        json!(made.to_rfc3339_opts(SecondsFormat::Secs, true)),
        json!(entry.strategy),
        json!(entry.settings),
        json!(entry.settings_hash),
        json!(entry.version),
    ]
}

pub(super) fn csv(saved: &[LogEntry], wanted: &Wanted) -> String {
    let lines = wanted.of(saved).0.into_iter();
    let lines = lines.map(|entry| csv_line(&values(entry)));
    format!("{}\n{}", KEYS.join(","), lines.collect::<String>())
}
