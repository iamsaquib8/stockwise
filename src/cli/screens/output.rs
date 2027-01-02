//! The tables, JSON and CSV of `stockwise screen check`.

use super::Screened;
use crate::cli::report::short;
use crate::cli::signals::prices::day_text;
use crate::cli::signals::{csv_line, wrapped};
use crate::cli::{OutputFormat, csv_escape};
use anyhow::Result;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use stockwise_engine::screen_log::{Change, SavedRow, SavedScreen};
use stockwise_engine::{KeptAs, Status, TomlStrategySpec, extension_text};

/// Lists up to this length are shown whole.
const SHORT_LIST: usize = 25;
/// How many symbols without an answer a long list shows with their reason.
const MOST_SILENT: usize = 5;
const NOT_ADVICE: &str = "Output of a rule you chose. Not advice.";
const LIST_OF_TODAY: &str = "The list is from today, so shares that failed before are missing.";
const LIST_IS_SAVED: &str =
    "Every screen is saved with its whole list, so those that fail from now on stay in it.";

pub(super) fn emit(
    screens: &[Screened],
    spec: &TomlStrategySpec,
    all: bool,
    format: OutputFormat,
) -> Result<()> {
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&json(screens))?),
        OutputFormat::Csv => {
            let screens = screens.iter().map(|one| &one.screen);
            print!("{}", csv(screens, |_| true));
        }
        OutputFormat::Human => print!("{}", human(screens, spec, all)),
    }
    Ok(())
}

pub(super) fn human(screens: &[Screened], spec: &TomlStrategySpec, all: bool) -> String {
    let mut out = String::new();
    for (n, one) in screens.iter().enumerate() {
        if n > 0 {
            out.push('\n');
        }
        out.push_str(&table(one, spec, all));
    }
    if screens.iter().any(|one| one.kind.is_some()) {
        let mut text = LIST_OF_TODAY.to_string();
        if screens.iter().all(|one| one.saved.is_ok()) {
            text.push_str(&format!(" {LIST_IS_SAVED}"));
        }
        out.push_str(&wrapped("  ", &text));
    }
    out.push_str(&wrapped("  ", NOT_ADVICE));
    out
}

pub(super) fn plural(n: usize, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

/// How many of a screen were chosen, in a sentence.
fn headline(one: &Screened) -> String {
    let rows = &one.screen.rows;
    let count = |test: fn(&SavedRow) -> bool| rows.iter().filter(|row| test(row)).count();
    let held = count(|row| row.status.is_held());
    let silent = count(|row| row.status == Status::NoAnswer);
    let mut text = if one.kind.is_none() {
        format!("{held} of {} meet your rule", plural(rows.len(), "holding"))
    } else {
        let passed = count(|row| row.status.passed());
        format!(
            "{held} of {} chosen, {passed} passed",
            plural(rows.len(), "symbol")
        )
    };
    if silent > 0 {
        text.push_str(&format!(", {silent} without an answer"));
    }
    match count(|row| row.status == Status::DoesNotApply) {
        0 => {}
        n => text.push_str(&format!(", and it does not apply to {n}")),
    }
    text.push('.');
    if let Some(day) = one.since {
        let (new, gone) = (
            count(|row| row.change == Some(Change::New)),
            count(|row| row.change == Some(Change::Gone)),
        );
        text.push_str(&format!(
            " Since {}: {new} new, {gone} gone.",
            day_text(day)
        ));
    }
    text
}

fn status(row: &SavedRow, holding: bool) -> &'static str {
    match row.status {
        Status::Chosen if holding => "MEETS",
        Status::Chosen if row.change == Some(Change::New) => "NEW",
        Status::Chosen => "CHOSEN",
        Status::Stays => "STAYS",
        _ if row.change == Some(Change::Gone) => "GONE",
        Status::NoRoom => "NO ROOM",
        Status::Out => "OUT",
        Status::DoesNotApply => "NOT FOR IT",
        Status::NoAnswer | Status::NotKnown => "NO ANSWER",
    }
}

/// Why it has its result, and for one that is chosen how far its price has run.
fn why(row: &SavedRow) -> String {
    match row.extension_atr.filter(|_| row.status.is_held()) {
        Some(atrs) => format!("{}; extension: {}", row.why, extension_text(atrs)),
        None => row.why.clone(),
    }
}

pub(super) fn days(row: &SavedRow) -> String {
    match row.days_to_sell {
        None => "-".into(),
        Some(days) if days < 0.1 => "under 0.1".into(),
        Some(days) if days < 10.0 => format!("{days:.1}"),
        Some(days) => format!("{days:.0}"),
    }
}

fn table(one: &Screened, spec: &TomlStrategySpec, all: bool) -> String {
    let SavedScreen {
        rows,
        currency,
        day,
        ..
    } = &one.screen;
    let holding = one.kind.is_none();
    let mut out = wrapped(
        "",
        &format!(
            "{} on {}, {currency}, after {}",
            one.screen.strategy,
            one.screen.list,
            day_text(*day)
        ),
    );
    out.push_str(&wrapped("", &headline(one)));
    // A reader has to see why nothing is known, but not two hundred times.
    let silent = rows.iter().filter(|row| row.status == Status::NoAnswer);
    let silent: Vec<&SavedRow> = silent.take(MOST_SILENT).collect();
    let shown = |row: &&SavedRow| {
        silent.iter().any(|one| std::ptr::eq(*one, *row))
            || all
            || holding
            || rows.len() <= SHORT_LIST
            || row.status.is_held()
            || row.change == Some(Change::Gone)
    };
    let (shown, left): (Vec<&SavedRow>, Vec<&SavedRow>) = rows.iter().partition(shown);
    let cells: Vec<[String; 6]> = (shown.iter())
        .map(|row| {
            [
                row.place
                    .map_or_else(|| "-".into(), |place| place.to_string()),
                short(&row.symbol.to_string()),
                status(row, holding).into(),
                row.rank.map_or_else(|| "-".into(), super::number),
                days(row),
                why(row),
            ]
        })
        .collect();
    let head = ["PLACE", "SYMBOL", "RESULT", "RANK", "DAYS TO SELL", "WHY"];
    let width = |column: usize| {
        let cells = cells.iter().map(|row| row[column].chars().count());
        cells.chain([head[column].len()]).max().unwrap_or_default()
    };
    // Without a ranking there are no places and ranks.
    let columns: Vec<usize> = (0..5)
        .filter(|c| spec.top.is_some() || ![0, 3].contains(c))
        .collect();
    let line = |row: [&str; 6]| {
        let mut start = String::from("  ");
        for &column in &columns {
            let width = width(column);
            let cell = row[column];
            if matches!(column, 1 | 2) {
                start.push_str(&format!("{cell:<width$}  "));
            } else {
                start.push_str(&format!("{cell:>width$}  "));
            }
        }
        // Under a narrow terminal's width the reasons would be one word a line.
        format!("{start}{}\n", row[5])
    };
    if !cells.is_empty() {
        out.push('\n');
        out.push_str(&line(head));
        for row in &cells {
            out.push_str(&line([
                &row[0], &row[1], &row[2], &row[3], &row[4], &row[5],
            ]));
        }
        out.push('\n');
    }
    if !left.is_empty() {
        let count = |test: fn(&Status) -> bool| left.iter().filter(|row| test(&row.status)).count();
        out.push_str(&wrapped(
            "  ",
            &format!(
                "Not shown: {} out, {} without room, {} without an answer. `--all` shows them with the reason.",
                count(|s| *s == Status::Out),
                count(|s| *s == Status::NoRoom),
                count(|s| {
                    matches!(s, Status::NoAnswer | Status::NotKnown | Status::DoesNotApply)
                })
            ),
        ));
    }
    if let Some(amount) = one
        .screen
        .amount
        .filter(|_| rows.iter().any(|r| r.days_to_sell.is_some()))
    {
        out.push_str(&wrapped(
            "  ",
            &format!(
                "Days to sell: for a position of {} {currency}, at 10% of the usual volume.",
                money(amount)
            ),
        ));
    }
    let saved = match one.saved {
        Ok(KeptAs::New) => "Saved: in your screens.".to_string(),
        Ok(KeptAs::Same) => "Saved: this day was saved before, with the same choice.".into(),
        Ok(KeptAs::Differs) => {
            "Saved: this day was saved before with another choice, and that one stays.".into()
        }
        Err(why) => format!("Not saved: {why}."),
    };
    out.push_str(&wrapped("  ", &saved));
    out
}

fn money(amount: Decimal) -> String {
    amount.round_dp(2).normalize().to_string()
}

/// One screen for a machine, in the documented form.
pub(super) fn screen_json(screen: &SavedScreen) -> Value {
    serde_json::to_value(screen).unwrap_or_default()
}

pub(super) fn json(screens: &[Screened]) -> Value {
    let screens = screens.iter().map(|one| {
        let mut out = screen_json(&one.screen);
        if one.kind.is_none() {
            out["list_kind"] = "holdings".into();
        }
        out["since"] = json!(one.since);
        out["saved"] = json!(one.saved.ok());
        out["not_saved"] = json!(one.saved.err());
        out
    });
    json!({ "screens": screens.collect::<Vec<_>>() })
}

/// One line for each symbol in each of `screens` that is `wanted`.
pub(super) fn csv<'a>(
    screens: impl Iterator<Item = &'a SavedScreen>,
    wanted: impl Fn(&SavedRow) -> bool,
) -> String {
    let head = [
        "day",
        "list",
        "currency",
        "strategy",
        "symbol",
        "kind",
        "status",
        "change",
        "place",
        "rank",
        "close",
        "days_to_sell",
        "why",
        "source",
        "price_day",
        "official_close",
        "extension_atr",
    ];
    let mut out = format!("{}\n", head.map(csv_escape).join(","));
    for screen in screens {
        for row in screen.rows.iter().filter(|row| wanted(row)) {
            out.push_str(&csv_line(&[
                json!(screen.day),
                json!(screen.list),
                json!(screen.currency.code()),
                json!(screen.strategy),
                json!(row.symbol.to_string()),
                json!(row.kind),
                json!(row.status),
                json!(row.change),
                json!(row.place),
                json!(row.rank),
                json!(row.close.map(|close| close.to_string())),
                json!(row.days_to_sell),
                json!(row.why),
                json!(row.source),
                json!(row.day),
                json!(row.official_close),
                json!(row.extension_atr),
            ]));
        }
    }
    out
}
