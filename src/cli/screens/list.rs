//! `screen list`: the saved screens.

use super::output::{csv, plural, screen_json};
use crate::cli::OutputFormat;
use crate::cli::report::short;
use crate::cli::signals::prices::day_text;
use crate::cli::signals::wrapped;
use anyhow::Result;
use serde_json::{Value, json};
use stockwise_engine::SavedScreen;
use stockwise_types::InstrumentId;

const NOTHING: &str = "No screens are saved yet. This makes and saves the first one:\n\n  \
     stockwise screen check examples/strategies/screen_momentum.toml --symbols AAPL,MSFT,JNJ,JPM,XOM\n";

/// Print those of `saved`, which has the newest first, that have one of `ids` and the settings with this `hash`.
pub(super) fn emit(
    saved: &[SavedScreen],
    ids: &[InstrumentId],
    hash: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    let of_rule = |one: &&SavedScreen| hash.is_none_or(|hash| one.settings_hash == hash);
    let has =
        |one: &&SavedScreen| ids.is_empty() || one.rows.iter().any(|row| ids.contains(&row.symbol));
    let shown: Vec<&SavedScreen> = saved.iter().filter(of_rule).filter(has).collect();
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&json(&shown, ids))?),
        OutputFormat::Csv => print!(
            "{}",
            csv(shown.into_iter(), |row| ids.is_empty()
                || ids.contains(&row.symbol))
        ),
        OutputFormat::Human if saved.is_empty() => print!("{NOTHING}"),
        OutputFormat::Human => print!("{}", human(&shown, ids)),
    }
    Ok(())
}

/// With `ids`, each screen has only their rows.
pub(super) fn json(shown: &[&SavedScreen], ids: &[InstrumentId]) -> Value {
    let screens = shown.iter().map(|one| {
        let mut one = (*one).clone();
        one.rows
            .retain(|row| ids.is_empty() || ids.contains(&row.symbol));
        screen_json(&one)
    });
    json!({ "screens": screens.collect::<Vec<_>>() })
}

pub(super) fn human(shown: &[&SavedScreen], ids: &[InstrumentId]) -> String {
    if shown.is_empty() {
        return "No saved screen fits.\n".into();
    }
    let mut out = String::new();
    for one in shown {
        let held = one.rows.iter().filter(|row| row.status.is_held());
        let names: Vec<String> = held.map(|row| short(&row.symbol.to_string())).collect();
        out.push_str(&wrapped(
            "",
            &format!(
                "{}: {} chose {} of {} from {}, {}",
                day_text(one.day),
                one.strategy,
                names.len(),
                plural(one.rows.len(), "symbol"),
                one.list,
                one.currency
            ),
        ));
        if ids.is_empty() {
            let names = if names.is_empty() {
                "none".into()
            } else {
                names.join(", ")
            };
            out.push_str(&wrapped("  ", &names));
        }
        for row in one.rows.iter().filter(|row| ids.contains(&row.symbol)) {
            let verdict = if row.status.is_held() {
                "chosen"
            } else {
                "not chosen"
            };
            let place = row
                .place
                .map_or_else(String::new, |place| format!(", place {place}"));
            let text = format!("{verdict}{place}: {}", row.why);
            out.push_str(&wrapped(
                &format!("  {}  ", short(&row.symbol.to_string())),
                &text,
            ));
        }
    }
    out.push_str("\nOutput of rules you chose. Not advice.\n");
    out
}
