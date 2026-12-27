//! The text and the CSV of `vault check`.

use super::{Checked, Missing, Report, is_index};
use crate::cli::csv_escape;
use crate::cli::report::short;
use chrono::{Datelike, NaiveDate, Weekday};
use std::fmt::Write;

/// Widest line.
const WIDTH: usize = 90;
/// Column at which the text of a finding starts.
const INDENT: usize = 18;
/// Most stretches of days in one finding. `--json` and `--csv` have all.
const MOST: usize = 8;

const MISSING: &str = "No price saved";
const JUMP: &str = "Jump";
const NO_VOLUME: &str = "No volume";
const ENDS_EARLY: &str = "Ends early";
const UNREADABLE: &str = "Unreadable";

pub(super) fn human(report: &Report) -> String {
    let own = report.source == "own";
    let whose = if own {
        "daily prices from your own files"
    } else {
        "saved daily prices"
    };
    let mut out = String::new();
    if report.symbols.is_empty() && report.not_saved.is_empty() {
        let command = if own { "import" } else { "pull" };
        let _ = writeln!(
            out,
            "There are no {whose} to check. `stockwise vault {command}` loads some."
        );
        return out;
    }
    let count = report.symbols.len();
    let plural = if count == 1 { "" } else { "s" };
    let _ = writeln!(out, "Checked the {whose} of {count} symbol{plural}.\n");
    for checked in &report.symbols {
        one(&mut out, checked);
    }
    if !report.not_saved.is_empty() {
        let names: Vec<_> = report.not_saved.iter().map(|id| short(id)).collect();
        out.push_str(&wrapped("Nothing saved of ", &names.join(", ")));
    }
    advice(&mut out, report, own);
    out
}

fn one(out: &mut String, checked: &Checked) {
    let name = short(&checked.instrument.to_string());
    let mut about = match (checked.first_day, checked.last_day) {
        (Some(first), Some(last)) => {
            format!("{first} to {last}, {}. ", counted(checked.days, "day"))
        }
        _ => String::new(),
    };
    if checked.is_clean() {
        about.push_str("Nothing odd found. ");
    }
    let is_coin = checked.instrument.is_crypto_pair();
    let others = checked.compared_with;
    let left = checked.weekdays_not_compared;
    if others > 0 && !is_coin {
        let _ = write!(
            about,
            "Compared with {} of its market. ",
            counted(others, "other")
        );
    } else if !is_coin && checked.days > 0 {
        about.push_str("No other saved symbol of its market to compare with. ");
    }
    if left > 0 {
        let _ = write!(
            about,
            "{} without a price could not be compared: {} a holiday or missing.",
            counted(left, "weekday"),
            if left == 1 {
                "it can be"
            } else {
                "each can be"
            },
        );
    }
    if !checked.has_volume && checked.days > 0 && !is_index(&checked.instrument) {
        about.push_str(" No day has a volume, which is usual for a fund.");
    }
    out.push_str(&wrapped(&format!("{name:<11} "), about.trim()));

    let mut line = |label: &str, text: String| {
        out.push_str(&wrapped(&format!("  {label:<14}: "), &text));
    };
    if !checked.missing_days.is_empty() {
        line(MISSING, missing(&checked.missing_days, is_coin));
    }
    if !checked.jumps.is_empty() {
        let jumps = checked.jumps.iter().map(|jump| {
            let change = jump.change_percent;
            let side = if change.is_sign_negative() {
                "below"
            } else {
                "above"
            };
            format!(
                "{}, close {}% {side} the one of {}",
                jump.day,
                change.abs(),
                jump.before
            )
        });
        line(JUMP, first_of(jumps.collect(), "jump"));
    }
    if !checked.days_without_volume.is_empty() {
        let days = &checked.days_without_volume;
        let stretches = stretches(days, |_, _| true).into_iter();
        line(
            NO_VOLUME,
            listed(days.len(), stretches.map(|days| (span(days), days.len()))),
        );
    }
    if let Some(ends) = &checked.ends_early {
        line(
            ENDS_EARLY,
            format!(
                "others go on to {}, {} more",
                ends.others_last_day,
                counted(ends.days, "trading day")
            ),
        );
    }
    if !checked.unreadable_months.is_empty() {
        let months: Vec<_> = checked
            .unreadable_months
            .iter()
            .map(|m| m.month.clone())
            .collect();
        line(
            UNREADABLE,
            format!("the file of {}", first_of(months, "month")),
        );
    }
}

fn counted(count: usize, one: &str) -> String {
    format!("{count} {one}{}", if count == 1 { "" } else { "s" })
}

/// What to add when `count` are left out.
fn and_more(count: usize, one: &str) -> String {
    match count {
        0 => String::new(),
        1 => format!("; and 1 more {one}"),
        _ => format!("; and {count} more {one}s"),
    }
}

fn first_of(mut items: Vec<String>, one: &str) -> String {
    let count = items.len();
    items.truncate(MOST);
    items.join("; ") + &and_more(count - items.len(), one)
}

/// `total` days in stretches, each with its length.
fn listed(total: usize, stretches: impl Iterator<Item = (String, usize)>) -> String {
    let (texts, lengths): (Vec<_>, Vec<_>) = stretches.take(MOST).unzip();
    let more = and_more(total - lengths.iter().sum::<usize>(), "day");
    format!("{}: {}{more}", counted(total, "day"), texts.join("; "))
}

fn missing(days: &[Missing], is_coin: bool) -> String {
    let dates: Vec<NaiveDate> = days.iter().map(|m| m.day).collect();
    let how_many = |m: &Missing| (m.traded, m.compared);
    let others = |m: &Missing| format!(" ({} of {} others traded)", m.traded, m.compared);
    // Said once when it is the same for all of them.
    let is_same = days.iter().all(|m| how_many(m) == how_many(&days[0]));
    let mut at = 0;
    let alike = |a: usize, b: usize| is_coin || how_many(&days[a]) == how_many(&days[b]);
    let texts = stretches(&dates, alike).into_iter().map(|stretch| {
        let mut text = span(stretch);
        if !is_coin && !is_same {
            text.push_str(&others(&days[at]));
        }
        at += stretch.len();
        (text, stretch.len())
    });
    let mut text = listed(days.len(), texts);
    if !is_coin && is_same {
        text.push_str(&others(&days[0]));
    }
    text
}

/// `days` in stretches without another weekday in between, where neighbours are also `alike` by their
/// positions.
fn stretches(days: &[NaiveDate], alike: impl Fn(usize, usize) -> bool) -> Vec<&[NaiveDate]> {
    let mut found = Vec::new();
    let mut start = 0;
    for next in 1..=days.len() {
        let goes_on = days.get(next).is_some_and(|day| {
            let before = days[next - 1];
            let apart = (*day - before).num_days();
            let over_weekend = apart == 3 && before.weekday() == Weekday::Fri;
            (apart == 1 || over_weekend) && alike(next - 1, next)
        });
        if !goes_on {
            found.push(&days[start..next]);
            start = next;
        }
    }
    found
}

fn span(days: &[NaiveDate]) -> String {
    match days {
        [first, .., last] => format!("{first} to {last}"),
        [day] => day.to_string(),
        [] => String::new(),
    }
}

/// What can be done about each kind of finding that is there.
fn advice(out: &mut String, report: &Report, own: bool) {
    let any = |found: fn(&Checked) -> bool| report.symbols.iter().any(found);
    let mut lines: Vec<(&str, String)> = Vec::new();
    if any(|c| !c.missing_days.is_empty()) {
        let recent = any(|c| c.missing_days.iter().any(|m| m.recent));
        let text = if own {
            "your file has no row for the day. If it traded, add the row and load the file again with \
             `stockwise vault import` and `--replace`."
                .to_string()
        } else {
            let soon = "Days of the last week can still come: `stockwise vault pull` asks for them again. ";
            format!(
                "the source had none, or one that nobody can have traded at. {}Otherwise a backtest goes on \
                 without the day. You can test on prices of another source with `stockwise vault import` and \
                 `--own-prices`.",
                if recent { soon } else { "" }
            )
        };
        lines.push((MISSING, text));
    }
    if any(|c| !c.jumps.is_empty()) {
        lines.push((
            JUMP,
            "a real move, or a split or bonus that the prices were not adjusted for. Look up what happened \
             that day. If it was a split, a backtest over it is wrong: begin it later with `--from`, or use \
             adjusted prices."
                .to_string(),
        ));
    }
    if any(|c| !c.days_without_volume.is_empty()) {
        lines.push((
            NO_VOLUME,
            "nobody traded, or the source left the volume out. Compare the day with another source when a \
             backtest trades on it."
                .to_string(),
        ));
    }
    if any(|c| c.ends_early.is_some()) {
        let text = if own {
            "load a file with newer prices with `stockwise vault import` and `--replace`, if there are any."
        } else {
            "`stockwise vault pull` with the symbol downloads newer days, if the source has any."
        };
        lines.push((ENDS_EARLY, text.to_string()));
    }
    if any(|c| !c.unreadable_months.is_empty()) {
        let own_flag = if own { " --own" } else { "" };
        lines.push((
            UNREADABLE,
            format!("`stockwise vault verify{own_flag}` says what is wrong and how to get the prices back."),
        ));
    }
    if lines.is_empty() {
        return;
    }
    out.push_str("\nWhat it can mean, and what you can do\n");
    for (label, text) in lines {
        out.push_str(&wrapped(&format!("  {label:<14}: "), &text));
    }
}

/// `start`, then `text` wrapped under [`INDENT`].
fn wrapped(start: &str, text: &str) -> String {
    let mut out = start.to_string();
    let mut used = start.chars().count();
    let mut is_first = true;
    for word in text.split_whitespace() {
        let len = word.chars().count();
        if !is_first && used + 1 + len > WIDTH {
            let _ = write!(out, "\n{:INDENT$}", "");
            used = INDENT;
            is_first = true;
        }
        if !is_first {
            out.push(' ');
            used += 1;
        }
        out.push_str(word);
        used += len;
        is_first = false;
    }
    out.truncate(out.trim_end().len());
    out.push('\n');
    out
}

/// One row for each fact. `saved` rows are the summary of a symbol.
pub(super) fn csv(report: &Report) -> String {
    let mut out = String::from(
        "instrument,finding,from,to,days,compared_with,traded,change_percent,recent,reason\n",
    );
    for checked in &report.symbols {
        let id = csv_escape(&checked.instrument.to_string());
        let mut row = |finding: &str, cells: [String; 8]| {
            let _ = writeln!(out, "{id},{finding},{}", cells.join(","));
        };
        let none = String::new;
        let date = |day: Option<NaiveDate>| day.map(|d| d.to_string()).unwrap_or_default();
        row(
            if checked.has_volume {
                "saved"
            } else {
                "saved_without_volume"
            },
            [
                date(checked.first_day),
                date(checked.last_day),
                checked.days.to_string(),
                checked.compared_with.to_string(),
                none(),
                none(),
                none(),
                none(),
            ],
        );
        for m in &checked.missing_days {
            let day = m.day.to_string();
            let (compared, traded) = (m.compared.to_string(), m.traded.to_string());
            let recent = m.recent.to_string();
            row(
                "missing_day",
                [
                    day.clone(),
                    day,
                    "1".into(),
                    compared,
                    traded,
                    none(),
                    recent,
                    none(),
                ],
            );
        }
        if checked.weekdays_not_compared > 0 {
            let days = checked.weekdays_not_compared.to_string();
            row(
                "weekdays_not_compared",
                [
                    none(),
                    none(),
                    days,
                    "0".into(),
                    none(),
                    none(),
                    none(),
                    none(),
                ],
            );
        }
        for jump in &checked.jumps {
            let (from, to) = (jump.before.to_string(), jump.day.to_string());
            let change = jump.change_percent.to_string();
            row(
                "jump",
                [from, to, none(), none(), none(), change, none(), none()],
            );
        }
        for day in &checked.days_without_volume {
            let day = day.to_string();
            row(
                "no_volume",
                [
                    day.clone(),
                    day,
                    "1".into(),
                    none(),
                    none(),
                    none(),
                    none(),
                    none(),
                ],
            );
        }
        if let Some(ends) = &checked.ends_early {
            let (from, to) = (date(checked.last_day), ends.others_last_day.to_string());
            row(
                "ends_early",
                [
                    from,
                    to,
                    ends.days.to_string(),
                    none(),
                    none(),
                    none(),
                    none(),
                    none(),
                ],
            );
        }
        for lost in &checked.unreadable_months {
            let month = lost.month.clone();
            let reason = csv_escape(&lost.reason);
            row(
                "unreadable_month",
                [
                    month.clone(),
                    month,
                    none(),
                    none(),
                    none(),
                    none(),
                    none(),
                    reason,
                ],
            );
        }
    }
    for id in &report.not_saved {
        let _ = writeln!(out, "{},not_saved,,,0,,,,,", csv_escape(id));
    }
    out
}
