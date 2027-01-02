//! The card, the table, JSON and CSV of `stockwise signal`.

use super::Row;
use super::prices::day_text;
use crate::cli::exchange_time::local_date;
use crate::cli::report::short;
use crate::cli::{OutputFormat, csv_escape};
use anyhow::Result;
use chrono::{DateTime, Datelike, NaiveDate};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use stockwise_engine::benchmark::{Benchmark, index_name, timing_sentence};
use stockwise_engine::{
    Answer, MIN_TRADES, Saved, ShareSignal, StrategyKind, TomlStrategySpec, extension_text,
};
use stockwise_types::{Bar, Side};
use stockwise_venues::Instead;

/// Widest line. The fixed sentences are up to this long.
const WIDTH: usize = 90;
/// Column at which the text of a card starts.
const INDENT: usize = 15;
const UNOFFICIAL: &str = "not official yet, using Yahoo's last price";
const OPENED: &str = "the market has opened since, so the price the rule would get is gone";
const NO_ANSWER: &str = "NO ANSWER";
pub(super) const NOT_USED: &str = "Your [risk] limits and the size in the file are not used here.";
const NOT_ADVICE: &str = "  Output of a rule you chose. Not advice.\n";

pub(super) fn emit(
    rows: &[Row],
    spec: &TomlStrategySpec,
    from_ns: i64,
    format: OutputFormat,
) -> Result<()> {
    match format {
        OutputFormat::Json => {
            let out = json(rows, spec, from_ns);
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        OutputFormat::Csv => print!("{}", csv(rows)),
        OutputFormat::Human => print!("{}", human(rows, spec, from_ns)),
    }
    Ok(())
}

/// A card for one share, a table for more. The test was asked for from `from_ns` on.
pub(super) fn human(rows: &[Row], spec: &TomlStrategySpec, from_ns: i64) -> String {
    match rows {
        [row] => card(row, spec),
        rows => table(rows, spec, from_ns),
    }
}

/// `start`, then `text` wrapped under its own first word. Line breaks and other control characters
/// in `text`, such as in the name of a strategy, count as spaces.
pub(in crate::cli) fn wrapped(start: &str, text: &str) -> String {
    let indent = start.chars().count();
    let mut out = start.to_string();
    let mut used = indent;
    let words = text.split(|c: char| c.is_whitespace() || c.is_control());
    for word in words.filter(|word| !word.is_empty()) {
        let len = word.chars().count();
        if used > indent && used + 1 + len > WIDTH {
            out.push_str(&format!("\n{:indent$}", ""));
            used = indent;
        }
        if used > indent {
            out.push(' ');
            used += 1;
        }
        out.push_str(word);
        used += len;
    }
    out.push('\n');
    out
}

fn line(label: &str, text: &str) -> String {
    wrapped(&format!("  {label:<11}: "), text)
}

fn name(row: &Row) -> String {
    short(&row.id.to_string())
}

/// The trading day of a bar that opened at `open_ns`.
fn day(signal: &ShareSignal, open_ns: i64) -> NaiveDate {
    local_date(&signal.instrument, open_ns)
}

pub(super) fn last_day(signal: &ShareSignal) -> NaiveDate {
    day(signal, signal.last_bar.open_ts_ns)
}

pub(super) fn percent(value: f64) -> String {
    // Adding zero turns -0.0 into 0.0.
    format!("{:.1}%", (value * 10.0).round() / 10.0 + 0.0)
}

/// A part of something in a sentence. Only nothing is 0%, and only all is 100%.
pub(super) fn part(pct: f64) -> String {
    match pct {
        p if p <= 0.0 => "0%".into(),
        p if p < 0.1 => "less than 0.1%".into(),
        p if p < 9.95 => format!("{p:.1}%"),
        p if p > 99.0 && p < 100.0 => "over 99%".into(),
        p => format!("{p:.0}%"),
    }
}

/// The last close without the digits that a feed's binary numbers add.
pub(super) fn close(bar: &Bar) -> String {
    price(bar.close.as_decimal())
}

pub(super) fn price(price: Decimal) -> String {
    price.round_dp(6).normalize().to_string()
}

/// Whether the order of an ENTER or EXIT has waited over a day or more on which too little traded.
fn still_waits(signal: &ShareSignal) -> bool {
    matches!(signal.answer, Answer::Enter | Answer::Exit)
        && signal
            .since_ns
            .is_some_and(|ns| ns < signal.last_bar.open_ts_ns)
}

/// Whether the first open after an ENTER or EXIT is gone.
fn open_is_gone(row: &Row, signal: &ShareSignal) -> bool {
    let orders = matches!(signal.answer, Answer::Enter | Answer::Exit);
    orders && (row.opened_since == Some(true) || still_waits(signal))
}

/// For a signal to buy: how far the price has run, such as `2.3 ATR above 50-day`.
fn bought_at(signal: &ShareSignal) -> Option<String> {
    let extension = signal.extension.filter(|_| signal.answer == Answer::Enter);
    extension.map(extension_text)
}

/// Why the rule buys nothing, when that is for another symbol that it looks at.
fn no_buy(signal: &ShareSignal) -> Option<String> {
    let why = signal.held_off.as_ref()?;
    let conditions = why.conditions.join(" and ");
    Some(if why.only {
        format!("your rule would give a buy signal now, but {conditions}")
    } else {
        format!("your rule does not buy while {conditions}")
    })
}

/// What to know about the test, but not why the rule never traded, which the trades say.
fn warnings(signal: &ShareSignal) -> Vec<String> {
    let told = signal.assessment.no_trades_reason.as_ref();
    let all = signal.assessment.warnings.iter();
    let others = all.filter(|warning| Some(*warning) != told).cloned();
    cut_orders(signal).into_iter().chain(others).collect()
}

/// What the volume limit did to the orders. Without it a rule that could hardly buy a falling share
/// looks far better than it was.
fn cut_orders(signal: &ShareSignal) -> Option<String> {
    let cut = &signal.result.volume.cut;
    let orders = match cut.len() {
        0 => return None,
        1 => "1 order got less than it wanted on its day".to_string(),
        n => format!("{n} orders got less than they wanted on their day"),
    };
    let unfilled = signal.unfilled_buys_pct().and_then(|pct| pct.to_f64());
    let bought = match unfilled {
        Some(pct) if cut.iter().any(|order| order.side == Side::Buy) => {
            format!(
                "Of what your rule wanted to buy, {} did not fill",
                part(pct)
            )
        }
        _ => "Only sales were cut".into(),
    };
    Some(format!(
        "{orders}, because too little was traded. {bought}. Holding is shown without this limit"
    ))
}

/// The rule with its settings.
fn rule(spec: &TomlStrategySpec) -> String {
    let settings = if spec.kind == StrategyKind::Rules {
        // The label names only the windows of the indicators.
        let settings = spec.signal_settings().0;
        settings.replacen("rules ", "", 1)
    } else {
        spec.params_label()
    };
    format!("{} {settings}", spec.name)
}

fn card(row: &Row, spec: &TomlStrategySpec) -> String {
    let start = |answer: &str| format!("{}   {answer}   ", name(row));
    let signal = match row.tested() {
        Ok(signal) => signal,
        Err(reason) => return wrapped(&start(NO_ANSWER), reason),
    };
    let last = day_text(last_day(signal));
    let mut out = wrapped(&start(signal.answer.word()), &headline(signal));
    let rule = format!("{}, on daily prices up to {last}", rule(spec));
    out.push_str(&line("Rule", &rule));
    if let Some(text) = bought_at(signal) {
        out.push_str(&line("Extension", &text));
    }
    if let Some(instead) = &row.instead {
        out.push_str(&line("Prices", &instead.text()));
    }
    if row.unofficial {
        out.push_str(&line("Close", UNOFFICIAL));
    }
    if let Some(holiday) = &row.holiday {
        out.push_str(&line("Note", &format!("market closed today for {holiday}")));
    }
    if open_is_gone(row, signal) {
        out.push_str(&line("Note", OPENED));
    }
    if let Some(why) = no_buy(signal) {
        out.push_str(&line("No buy", &why));
    }
    if let Some(blocked) = &signal.blocked_reason {
        out.push_str(&line("Blocked", blocked));
    }
    if let Some(badge) = &signal.earnings_badge {
        out.push_str(&line("Earnings", badge));
    }
    for warning in warnings(signal) {
        out.push_str(&line("Note", &warning));
    }
    out.push_str(&record(signal, &last));
    out.push_str(&line("Trades", &trades(signal)));
    if let Some(confidence) = signal.assessment.timing_confidence {
        let text = timing_sentence(confidence);
        // The score gets a line of its own.
        let (text, score) = text.split_at(text.find("(score").unwrap_or(text.len()));
        out.push_str(&line("Timing", text));
        if !score.is_empty() {
            out.push_str(&format!("{:INDENT$}{score}\n", ""));
        }
    }
    if let Some(note) = &signal.assessment.index_note {
        out.push_str(&line("No index", note));
    }
    if let Some(saved) = &row.saved {
        out.push_str(&line("Saved", &log_text(saved, &last)));
    }
    out.push_str(NOT_ADVICE);
    out
}

/// What became of an answer for the day `last` in the signal log.
fn log_text(saved: &Result<Saved, &'static str>, last: &str) -> String {
    match saved {
        Ok(Saved::New) => "in your signal log".into(),
        Ok(Saved::Same) => "in your signal log, by an earlier check".into(),
        Ok(Saved::Differs { first }) => format!(
            "an earlier check of {last} said {}, and your signal log keeps that",
            first.word()
        ),
        Err(why) => format!("no, {why}"),
    }
}

/// [`log_text`] for a list.
fn log_lines(answered: &[(&Row, &ShareSignal)]) -> String {
    let count = |wanted: &dyn Fn(&Saved) -> bool| {
        let saved = answered.iter().filter_map(|(row, _)| row.saved.as_ref());
        saved.flatten().filter(|saved| wanted(saved)).count()
    };
    let (all, new) = (count(&|_| true), count(&|saved| *saved == Saved::New));
    let mut out = String::new();
    if all > 0 {
        let answers = if all == 1 { "answer" } else { "answers" };
        let earlier = match all - new {
            0 => String::new(),
            n => format!(", {n} of them by an earlier check"),
        };
        let text = format!("{all} {answers} in your signal log{earlier}.");
        out.push_str(&wrapped("  Saved: ", &text));
    }
    for (row, signal) in answered {
        if let Some(Ok(saved @ Saved::Differs { .. })) = &row.saved {
            let text = log_text(&Ok(saved.clone()), &day_text(last_day(signal)));
            out.push_str(&wrapped("  ", &format!("{}: {text}", name(row))));
        }
    }
    let whys = answered.iter().filter_map(|(row, _)| row.saved.as_ref());
    let whys: BTreeSet<&str> = whys
        .filter_map(|saved| saved.as_ref().err().copied())
        .collect();
    for why in whys {
        out.push_str(&wrapped("  Not saved: ", why));
    }
    out
}

fn headline(signal: &ShareSignal) -> String {
    let Some(since) = signal.since_ns.map(|ns| day_text(day(signal, ns))) else {
        return "your rule has not bought in this period".into();
    };
    let waiting = |order: &str| {
        if still_waits(signal) {
            format!("; the {order} is still waiting, because too little was traded")
        } else {
            String::new()
        }
    };
    match signal.answer {
        Answer::Enter => format!("your rule gave a buy signal on {since}{}", waiting("buy")),
        Answer::Exit => format!("your rule gave a sell signal on {since}{}", waiting("sale")),
        Answer::Hold => format!("your rule bought on {since}. Not a signal to buy now"),
        Answer::Out | Answer::NoAnswer(_) => match signal.waits {
            Some(1) => format!(
                "your rule sold on {since}, and waits until 1 more day has ended before it buys again"
            ),
            Some(days) => format!(
                "your rule sold on {since}, and waits until {days} more days have ended before it buys again"
            ),
            None => format!("your rule sold on {since}"),
        },
    }
}

/// The returns of the rule, of holding and of the index.
fn record(signal: &ShareSignal, last: &str) -> String {
    let first = day_text(day(signal, signal.first_ns));
    let invested = if signal.result.volume.cut.is_empty() {
        "whole account".to_string()
    } else {
        let average = signal.assessment.exposure.avg_cash_used_pct;
        format!("on average {} of the account", part(average))
    };
    let mut out = line(
        "Record",
        &format!("{first} to {last}, {invested} in this share, after costs"),
    );
    let mut add = |name: &str, return_pct: f64, note: &str| {
        let value = percent(return_pct);
        out.push_str(&format!("{:INDENT$}{name:<12}{value:>9}{note}\n", ""));
    };
    add("Your rule", signal.result.total_return_pct, "");
    add(
        "Holding it",
        signal.assessment.buy_and_hold.total_return_pct,
        "",
    );
    if let Some(index) = &signal.assessment.index {
        let name = index_name(&index.symbol);
        // " with dividends" or " without dividends"
        let (name, note) = name.split_at(name.find(" with").unwrap_or(name.len()));
        add(name, index.total_return_pct, note);
    }
    out.push_str(&format!("{:INDENT$}{NOT_USED}\n", ""));
    out
}

fn trades(signal: &ShareSignal) -> String {
    if let Some(why) = &signal.assessment.no_trades_reason {
        let why = why.strip_suffix(" in this period").unwrap_or(why);
        return format!("no trades in this period: {why}");
    }
    let closed = signal.result.trades;
    let mut text = format!(
        "{closed} closed, {} at a profit",
        signal.result.winning_trades
    );
    if closed < MIN_TRADES {
        text.push_str(&format!(". Too few to judge (needs {MIN_TRADES})"));
    }
    text
}

/// How the rule did on the shares whose records can be compared.
struct Summary {
    beat_holding: usize,
    counted: usize,
    /// Left out, because their history is shorter.
    shorter: usize,
    /// Left out, because too much of what the rule wanted to buy did not fill.
    thin: usize,
    /// The middle one of the points ahead of holding, where the rule traded.
    median_points: Option<f64>,
}

fn summary(rows: &[Row]) -> Summary {
    let tested = || rows.iter().filter_map(|row| row.tested().ok());
    let counted: Vec<_> = tested().filter(|signal| signal.is_counted()).collect();
    let shorter = tested().filter(|signal| !signal.full_period).count();
    let mut ahead: Vec<f64> = counted
        .iter()
        .filter_map(|signal| signal.ahead_of_holding())
        .collect();
    ahead.sort_by(f64::total_cmp);
    Summary {
        beat_holding: ahead.iter().filter(|points| **points > 0.0).count(),
        counted: counted.len(),
        shorter,
        thin: tested().count() - counted.len() - shorter,
        // With an even number, the average of the two in the middle.
        median_points: match ahead.len() {
            0 => None,
            n => Some((ahead[(n - 1) / 2] + ahead[n / 2]) / 2.0),
        },
    }
}

impl Summary {
    fn text(&self) -> String {
        let mut out = match self.counted {
            0 if self.thin > 0 => "No share can be compared with holding.".to_string(),
            0 => "No share has prices for the whole period.".to_string(),
            n => format!(
                "Your rule beat holding on {} of {n} share{}.",
                self.beat_holding,
                if n == 1 { "" } else { "s" }
            ),
        };
        if let Some(points) = self.median_points {
            let whole = points.round().abs();
            let unit = if whole == 1.0 { "point" } else { "points" };
            out.push_str(&match points.round() {
                0.0 => " Middle result: level with holding.".to_string(),
                p if p > 0.0 => format!(" Middle result: {whole} {unit} ahead of holding."),
                _ => format!(" Middle result: {whole} {unit} behind holding."),
            });
        }
        match self.shorter {
            0 => {}
            1 => out.push_str(" 1 share has a shorter history and is not counted."),
            n => out.push_str(&format!(
                " {n} shares have a shorter history and are not counted."
            )),
        }
        match self.thin {
            0 => {}
            1 => out.push_str(" 1 share trades too little for this test and is not counted."),
            n => out.push_str(&format!(
                " {n} shares trade too little for this test and are not counted."
            )),
        }
        out
    }
}

/// What a list tested, and on which days.
fn tested(answered: &[(&Row, &ShareSignal)], spec: &TomlStrategySpec, from_ns: i64) -> String {
    let from = day_text(DateTime::from_timestamp_nanos(from_ns).date_naive());
    let days: BTreeSet<NaiveDate> = answered.iter().map(|(_, s)| last_day(s)).collect();
    let several = if days.len() > 1 {
        ", depending on the market"
    } else {
        ""
    };
    let days: Vec<String> = days.into_iter().map(day_text).collect();
    format!(
        "{}, tested from {from} up to {}{several}.",
        rule(spec),
        days.join(" or ")
    )
}

fn table(rows: &[Row], spec: &TomlStrategySpec, from_ns: i64) -> String {
    let answered: Vec<(&Row, &ShareSignal)> = rows
        .iter()
        .filter_map(|row| Some((row, row.tested().ok()?)))
        .collect();
    let mut out = String::new();
    let mut lines: Vec<Vec<String>> = Vec::new();
    if answered.is_empty() {
        lines.push(["SHARE", "SIGNAL", "REASON"].map(String::from).to_vec());
    } else {
        out.push_str(&wrapped("", &summary(rows).text()));
        out.push_str(&wrapped("Rule: ", &tested(&answered, spec, from_ns)));
        out.push('\n');
        let head = ["SHARE", "SIGNAL", "SINCE", "RULE", "HOLDING", "TRADES"];
        lines.push(head.map(String::from).to_vec());
    }
    lines.extend(rows.iter().map(|row| match row.tested() {
        Ok(signal) => cells(row, signal),
        Err(reason) => vec![name(row), NO_ANSWER.into(), reason.into()],
    }));
    // The reason of a NO ANSWER runs across the other columns.
    let width = |column: usize| {
        let cells = lines.iter().filter(|cells| column < 2 || cells.len() > 3);
        let lengths = cells.filter_map(|cells| Some(cells.get(column)?.chars().count()));
        lengths.max().unwrap_or(0)
    };
    let [a, b, c, d, e] = [0, 1, 2, 3, 4].map(width);
    for cells in &lines {
        let start = format!("  {:<a$}  {:<b$}  ", cells[0], cells[1]);
        match &cells[2..] {
            [since, rule, holding, trades] => out.push_str(&format!(
                "{start}{since:<c$}  {rule:>d$}  {holding:>e$}  {trades}\n"
            )),
            rest => out.push_str(&wrapped(&start, &rest.concat())),
        }
    }
    if answered.is_empty() {
        return out;
    }
    out.push('\n');
    out.push_str(&notes(&answered));
    out.push_str(&log_lines(&answered));
    out.push_str(
        "  These shares are on your list today. Shares that failed and left the market are missing,\n  \
         so the records look better than they were.\n",
    );
    out.push_str(&format!("  {NOT_USED}\n{NOT_ADVICE}"));
    out
}

fn cells(row: &Row, signal: &ShareSignal) -> Vec<String> {
    let last = last_day(signal);
    let since = signal.since_ns.map(|ns| day(signal, ns));
    let mut trades = match signal.result.trades {
        _ if signal.result.fills.is_empty() => "no trades".to_string(),
        n if n < MIN_TRADES => format!("{n}, too few"),
        n => n.to_string(),
    };
    if !signal.full_period {
        let first = day_text(day(signal, signal.first_ns));
        trades.push_str(&format!("; starts {first}"));
    }
    if signal.trades_too_little() {
        trades.push_str("; trades too little");
    }
    vec![
        name(row),
        signal.answer.word().into(),
        since.map_or("-".into(), |day| {
            if day.year() == last.year() {
                day.format("%-d %b").to_string()
            } else {
                day_text(day)
            }
        }),
        percent(signal.result.total_return_pct),
        percent(signal.assessment.buy_and_hold.total_return_pct),
        trades,
    ]
}

/// What a card says about single shares.
fn notes(answered: &[(&Row, &ShareSignal)]) -> String {
    let named = |wanted: &dyn Fn(&Row, &ShareSignal) -> bool, text: &str| {
        let rows = answered.iter().filter(|(row, signal)| wanted(row, signal));
        let names: Vec<String> = rows.map(|(row, _)| name(row)).collect();
        if names.is_empty() {
            return String::new();
        }
        wrapped("  ", &format!("{}: {text}", names.join(", ")))
    };
    let mut out = named(&|row, _| row.unofficial, &format!("close {UNOFFICIAL}"));
    let mut by_holiday: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for (row, _) in answered {
        if let Some(holiday) = row.holiday.as_deref() {
            by_holiday.entry(holiday).or_default().push(name(row));
        }
    }
    for (holiday, names) in by_holiday {
        out.push_str(&wrapped(
            "  ",
            &format!("{}: market closed today for {holiday}", names.join(", ")),
        ));
    }
    for (row, signal) in answered {
        if let Some(text) = bought_at(signal) {
            let text = format!("{}: extension: {text}", name(row));
            out.push_str(&wrapped("  ", &text));
        }
    }
    out.push_str(&named(&open_is_gone, OPENED));
    for instead in answered.iter().filter_map(|(row, _)| row.instead.as_ref()) {
        out.push_str(&wrapped("  ", &instead.text()));
    }
    // Mostly the same index for all.
    let mut by_reason: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (row, signal) in answered {
        if let Some(why) = no_buy(signal) {
            by_reason.entry(why).or_default().push(name(row));
        }
    }
    for (why, names) in by_reason {
        out.push_str(&wrapped("  ", &format!("{}: {why}", names.join(", "))));
    }
    for (row, signal) in answered {
        let warnings = warnings(signal);
        if !warnings.is_empty() {
            out.push_str(&wrapped(
                "  ",
                &format!("{}: {}", name(row), warnings.join("; ")),
            ));
        }
    }
    out
}

pub(super) fn json(rows: &[Row], spec: &TomlStrategySpec, from_ns: i64) -> Value {
    let summary = summary(rows);
    let shares = rows.iter().map(|row| fields(row).into_iter().collect());
    json!({
        "strategy": spec.name,
        "settings": spec.signal_settings().0,
        "period_from": DateTime::from_timestamp_nanos(from_ns).date_naive(),
        "shares": shares.collect::<Vec<Value>>(),
        "beat_holding": summary.beat_holding,
        "counted": summary.counted,
        "median_points": summary.median_points,
    })
}

/// The keys of a share in JSON, which are the columns in CSV. Without an answer only the first three
/// have a value, the share is not counted, and there are no warnings.
fn fields(row: &Row) -> [(&'static str, Value); 31] {
    let tested = row.tested();
    let signal = tested.ok();
    let of = |value: &dyn Fn(&ShareSignal) -> Value| signal.map_or(Value::Null, value);
    let word = signal.map_or("no_answer", |signal| signal.answer.key());
    let kept = row.saved.as_ref().and_then(|saved| saved.as_ref().ok());
    let in_log = kept.map(|saved| match saved {
        Saved::Differs { first } => first.key(),
        Saved::New | Saved::Same => word,
    });
    let not_saved = row.saved.as_ref().and_then(|saved| saved.as_ref().err());
    // Why the rule never traded can be one of the warnings already.
    let warnings: Vec<String> = signal.map_or_else(Vec::new, |signal| {
        let why = signal.assessment.no_trades_reason.iter().cloned();
        why.chain(warnings(signal)).collect()
    });
    let index = |signal: &ShareSignal, value: &dyn Fn(&Benchmark) -> Value| {
        signal.assessment.index.as_ref().map_or(Value::Null, value)
    };
    [
        ("symbol", json!(row.id)),
        ("signal", json!(word)),
        ("reason", json!(tested.err())),
        (
            "since",
            of(&|s| json!(s.since_ns.map(|since| day(s, since)))),
        ),
        ("day", of(&|s| json!(last_day(s)))),
        ("close", of(&|s| json!(close(&s.last_bar)))),
        (
            "currency",
            of(&|s| json!(s.result.initial_cash.currency.code())),
        ),
        ("official_close", of(&|_| json!(row.is_official()))),
        ("opened_since", of(&|_| json!(row.opened_since))),
        ("full_period", of(&|s| json!(s.full_period))),
        (
            "counted_share",
            json!(signal.is_some_and(ShareSignal::is_counted)),
        ),
        ("return_pct", of(&|s| json!(s.result.total_return_pct))),
        (
            "holding_pct",
            of(&|s| json!(s.assessment.buy_and_hold.total_return_pct)),
        ),
        (
            "index_pct",
            of(&|s| index(s, &|i| json!(i.total_return_pct))),
        ),
        ("index", of(&|s| index(s, &|i| json!(i.symbol)))),
        ("trades", of(&|s| json!(s.result.trades))),
        ("winning_trades", of(&|s| json!(s.result.winning_trades))),
        (
            "enough_trades",
            of(&|s| json!(s.result.trades >= MIN_TRADES)),
        ),
        (
            "timing_confidence",
            of(&|s| json!(s.assessment.timing_confidence)),
        ),
        ("warnings", json!(warnings)),
        (
            "saved",
            json!(kept.map(|saved| match saved {
                Saved::New => "new",
                Saved::Same | Saved::Differs { .. } => "earlier",
            })),
        ),
        ("saved_signal", json!(in_log)),
        ("not_saved", json!(not_saved)),
        ("source", of(&|_| json!(row.source()))),
        (
            "source_note",
            of(&|_| json!(row.instead.as_ref().map(Instead::text))),
        ),
        ("waits_days", of(&|s| json!(s.waits))),
        (
            "no_buy_because",
            of(&|s| json!(s.held_off.as_ref().map(|why| &why.conditions))),
        ),
        (
            "would_buy_otherwise",
            of(&|s| json!(s.held_off.as_ref().map(|why| why.only))),
        ),
        ("blocked_reason", of(&|s| json!(s.blocked_reason))),
        ("earnings_badge", of(&|s| json!(s.earnings_badge))),
        ("extension_atr", of(&|s| json!(s.extension))),
    ]
}

pub(super) fn csv(rows: &[Row]) -> String {
    let mut out = String::new();
    for (n, row) in rows.iter().enumerate() {
        let (keys, values): (Vec<&str>, Vec<Value>) = fields(row).into_iter().unzip();
        if n == 0 {
            out.push_str(&format!("{}\n", keys.join(",")));
        }
        out.push_str(&csv_line(&values));
    }
    out
}

pub(in crate::cli) fn csv_line(values: &[Value]) -> String {
    let cells = values.iter().map(|value| match value {
        Value::Null => String::new(),
        Value::String(text) => csv_escape(text),
        Value::Array(texts) => {
            let texts: Vec<&str> = texts.iter().filter_map(Value::as_str).collect();
            csv_escape(&texts.join("; "))
        }
        Value::Number(number) if number.is_f64() => {
            format!("{:.4}", number.as_f64().unwrap_or_default())
        }
        other => other.to_string(),
    });
    format!("{}\n", cells.collect::<Vec<_>>().join(","))
}
