//! The saved backtests as finished HTML.

use super::backtests::{Opened, Shelf, Test};
use super::chart::{Line as Drawn, Scale, as_table, frame, key};
use super::facts::View;
use super::page::{esc, hidden, markets, signed, told, without_numbers};
use super::strategies_page::{axis, code, of, percent, plain};
use crate::cli::report_html::{MONTHS, with_sign};
use crate::cli::run_compare::apart;
use crate::cli::tested;
use chrono::{DateTime, Local, NaiveDate};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use stockwise_engine::breakdown::YearReturns;
use stockwise_engine::insights::{LUCK_PBO, TestFact, judge};
use stockwise_engine::{SavedTest, TestCurve, TestCurves, TestResults};
use stockwise_venues::backup::NOT_KEPT;

const EXAMPLE: &str = "stockwise backtest sma-cross --symbols AAPL";
/// Lines in the list. More would only make the page slow.
const SHOWN: usize = 100;
/// Letters of the settings in the list. The open test has all of them.
const LETTERS: usize = 90;
/// Where nothing is to be said.
const NONE: &str = "–";

type Points = Vec<(NaiveDate, f64)>;

/// What a refresh of the view replaces. `is_on` says whether new backtests are saved.
pub(super) fn backtests(
    view: &View,
    shelf: &Result<Shelf, String>,
    opened: Opened,
    is_on: bool,
) -> String {
    let mut out = markets(view);
    let shelf = match shelf {
        Ok(shelf) => shelf,
        Err(why) => {
            out += &lead("", "Your saved backtests cannot be read.", &esc(why));
            return out;
        }
    };
    if opened.first.is_some() {
        out += &open_lead(shelf);
        out += &open_tests(shelf);
    } else {
        let (title, detail) = headline(shelf);
        out += &lead("", &esc(&title), &esc(&detail));
    }
    if !is_on {
        out += "<section class=\"wrap piece\"><p class=\"small\">New backtests are not saved: <code>test_log = false</code> is in your \
                settings file.</p></section>";
    }
    if shelf.tests.is_empty() {
        let _ = write!(
            out,
            "<section class=\"wrap piece\"><p>This makes and saves the first one:</p>{}</section>",
            command(EXAMPLE)
        );
        return out;
    }
    out + &list(shelf, opened)
}

fn lead(back: &str, title: &str, detail: &str) -> String {
    format!("<div class=\"lead\">{back}<h1>{title}</h1><p>{detail}</p></div></div></div>")
}

/// What is left of a test that is no longer in the list.
pub(super) fn gone(view: &View) -> String {
    markets(view)
        + &lead(
            BACK,
            "This backtest is no longer in your list.",
            "The file with your backtests was removed or changed.",
        )
}

const BACK: &str = "<p class=\"back\"><a href=\"backtests\">Backtests</a></p>";

/// The return and that of holding, where the test bought something and both are known.
fn both(results: Option<&TestResults>) -> Option<(f64, f64)> {
    let results = results.filter(|results| results.sharpe.is_some())?;
    Some((results.return_pct, results.hold_pct?))
}

fn headline(shelf: &Shelf) -> (String, String) {
    let all = shelf.tests.len();
    if all == 0 {
        let detail = "A backtest shows what the rules you chose would have done with past prices.";
        return ("No backtest is saved yet.".into(), detail.into());
    }
    if shelf.lines().iter().all(|line| line.len() > 1) {
        let detail = "Past prices, not real trades. The best of many looks good by luck alone.";
        return (
            format!("All {all} saved backtests were tried in a grid."),
            detail.into(),
        );
    }
    // Those of a grid were tried to find the best one, so they say nothing about how often a test beat holding.
    let lines = shelf.lines();
    let single = lines
        .iter()
        .filter(|line| line.len() == 1)
        .flat_map(|line| line.iter());
    let single: Vec<&Test> = single.collect();
    let known: Vec<(f64, f64)> = (single.iter())
        .filter_map(|test| both(test.entry.results.as_ref()))
        .collect();
    let beat = known
        .iter()
        .filter(|(own, hold)| apart(*own, *hold) > 0.into());
    let title = match (beat.count(), known.len()) {
        (_, 0) => "None of your saved backtests can be compared with holding.".into(),
        (0, 1) => "Your saved backtest did not beat holding.".into(),
        (_, 1) => "Your saved backtest beat holding.".into(),
        (0, n) => format!("None of your {n} saved backtests beat holding."),
        (beat, n) => format!("{beat} of your {n} saved backtests beat holding."),
    };
    let mut detail = String::from("Past prices, not real trades.");
    if all > 1 {
        let _ = write!(
            detail,
            " {all} backtests with {} different setting{}: the more you try, the better the best one looks by luck.",
            shelf.different,
            if shelf.different == 1 { "" } else { "s" }
        );
    }
    match single.len() - known.len() {
        0 => {}
        _ if known.is_empty() => {}
        1 => detail += " One has nothing to compare.",
        n => {
            let _ = write!(detail, " {n} have nothing to compare.");
        }
    }
    if all > single.len() {
        let _ = write!(
            detail,
            " The first number leaves out {} that were tried in a grid.",
            all - single.len()
        );
    }
    (title, detail)
}

fn open_lead(shelf: &Shelf) -> String {
    let mut detail = String::from("Past prices, not real trades.");
    let title = match &shelf.open[..] {
        [(a, _), (b, _)] => {
            let (one, other) = (&a.entry, &b.entry);
            let (mut mine, mut theirs) = (one.symbols.clone(), other.symbols.clone());
            mine.sort();
            theirs.sort();
            let differ = match (
                mine != theirs,
                (&one.from, &one.to) != (&other.from, &other.to),
            ) {
                (true, true) => "other symbols and other days",
                (true, false) => "other symbols",
                (false, true) => "other days",
                (false, false) => "",
            };
            if !differ.is_empty() {
                let _ = write!(
                    detail,
                    " These two were tested on {differ}, so their returns do not say which rules did better."
                );
            }
            match (&one.strategy, &other.strategy) {
                (a, b) if a == b => format!("Two tests of {a} on the same scale."),
                (a, b) => format!("{a} and {b} on the same scale."),
            }
        }
        [(test, curves), ..] => judge(&fact(test, curves.as_ref())).answer,
        [] => String::new(),
    };
    lead(BACK, &told(&title), &esc(&detail))
}

/// The test in the words of the first page. What is not known is left out.
fn fact(test: &Test, curves: Option<&TestCurves>) -> TestFact {
    let entry = &test.entry;
    let summary = SavedTest::from_entry(entry);
    let falls = |curves: &TestCurves| {
        let holding = curves.holding.as_ref()?;
        Some((curves.strategy.fall_pct, holding.fall_pct))
    };
    let index = summary
        .index
        .map(|idx| (idx.name, idx.return_pct))
        .or_else(|| {
            curves
                .and_then(|curves| curves.index.as_ref())
                .map(|index| (index.name.clone(), index.return_pct))
        });
    TestFact {
        strategy: summary.strategy,
        symbols: vec![test.on()],
        from: summary.from,
        to: summary.to,
        tested_at: summary.tested_at,
        return_pct: summary.return_pct.unwrap_or(0.0),
        hold_pct: summary.hold_pct,
        index,
        invested_pct: curves.map(|curves| curves.invested_pct),
        // As on the first page: of several symbols the two are not counted on the same prices.
        falls_pct: curves.filter(|_| !summary.is_basket).and_then(falls),
        pbo: summary.pbo,
        no_trades: curves.and_then(|curves| {
            curves
                .no_trades
                .as_deref()
                .map(crate::cli::last_test::plain)
        }),
        note: None,
        command: String::new(),
        larger: String::new(),
        curves: Vec::new(),
    }
}

fn open_tests(shelf: &Shelf) -> String {
    let lines: Vec<Option<Lines>> = (shelf.open.iter())
        .map(|(_, curves)| curves.as_ref().map(Lines::of))
        .collect();
    // Two tests have the same scale, from the first day of both to the last one.
    let scale = |of: fn(&Lines) -> &[(usize, String, Points)]| {
        let all = lines.iter().flatten().flat_map(of);
        Scale::new(all.flat_map(|(_, _, points)| points.iter().copied()))
    };
    let scales = (scale(|l| &l.returns), scale(|l| &l.falls));
    let two = shelf.open.len() > 1;
    let mut out = format!(
        "<section class=\"wrap piece\"><div class=\"{}\">",
        if two { "two pair" } else { "tests" }
    );
    for ((test, curves), lines) in shelf.open.iter().zip(&lines) {
        out += "<div><div>";
        out += &words(test, curves.as_ref(), two);
        out += "</div><div>";
        if let (Some(curves), Some(lines)) = (curves, lines) {
            out += &drawn(test, lines, &scales);
            out += &months(&curves.years);
        } else if test.entry.results.is_some() {
            out += "<p>No curve is kept of this backtest. StockWise keeps one for each new backtest, but not for those of a grid. \
                    This command makes it again with a curve:</p>";
        }
        if let (None, Some(text)) = (curves, &test.entry.command) {
            out += &command(text);
        }
        out += &numbers(test, curves.as_ref());
        if let Some(curves) = curves {
            out += &notes(test, &curves.notes);
            if let Some(text) = &test.entry.command {
                out += "<h3>Test it again</h3>";
                out += &command(text);
            }
        }
        if test.entry.command.is_none() {
            out += "<p class=\"small\">There is no command to repeat it, because the rule was only in a chat with an AI app.</p>";
        }
        out += "</div></div>";
    }
    out + "</div></section>"
}

/// The lines about holding and luck, which stand above every chart.
fn words(test: &Test, curves: Option<&TestCurves>, two: bool) -> String {
    let entry = &test.entry;
    let mut out = String::new();
    let fact = fact(test, curves);
    let verdict = judge(&fact);
    if two {
        let _ = write!(
            out,
            "<h2>{} <span class=\"small\">{}</span></h2>",
            esc(&entry.strategy),
            esc(&cut(test.settings(), LETTERS))
        );
    }
    if entry.results.is_none() {
        let _ = write!(
            out,
            "<p class=\"answer\">Its results are not kept, {NOT_KEPT}.</p>"
        );
        return out;
    }
    if two {
        let _ = write!(out, "<p class=\"answer\">{}</p>", told(&verdict.answer));
    }
    let _ = write!(out, "<p>{}</p>", told(&verdict.compare));
    if !verdict.luck.is_empty() {
        // An older line does not say whether it was checked.
        let checked = entry
            .results
            .as_ref()
            .is_some_and(|r| r.drawdown_pct.is_some());
        let luck = if checked {
            &verdict.luck
        } else {
            "It is not known whether it was checked for luck."
        };
        let _ = write!(out, "<p>{}</p>", esc(luck));
    }
    if test.tried > 1 {
        let _ = write!(
            out,
            "<p>You tested {} settings on {} in an overlapping period. The best of many looks good by luck alone.</p>",
            test.tried,
            if entry.symbols.len() == 1 {
                "this symbol"
            } else {
                "these symbols"
            }
        );
    }
    out
}

/// What the two charts of a test show: class, name and points of each line.
struct Lines {
    returns: Vec<(usize, String, Points)>,
    falls: Vec<(usize, String, Points)>,
}

impl Lines {
    fn of(curves: &TestCurves) -> Self {
        let points = |curve: &TestCurve| -> Points {
            let values = curves.days.iter().zip(&curve.pct);
            values
                .filter_map(|(day, pct)| Some((*day, (*pct)?)))
                .collect()
        };
        let all = [
            Some(&curves.strategy),
            curves.holding.as_ref(),
            curves.index.as_ref(),
        ];
        let named = |(n, curve): (usize, Option<&TestCurve>)| {
            curve.map(|curve| (n, curve.name.clone(), points(curve)))
        };
        let returns: Vec<_> = all.into_iter().enumerate().filter_map(named).collect();
        let falls = returns.iter().filter(|(n, ..)| *n < 2);
        let falls = falls.map(|(n, name, points)| (*n, name.clone(), below_the_best(points)));
        Self {
            falls: falls.collect(),
            returns,
        }
    }
}

/// How far each value is below the highest one before it, in percent.
fn below_the_best(points: &Points) -> Points {
    let mut best = 0.0_f64;
    let fall = |(day, pct): &(NaiveDate, f64)| {
        best = best.max(*pct);
        (*day, ((100.0 + pct) / (100.0 + best) - 1.0) * 100.0)
    };
    points.iter().map(fall).collect()
}

fn drawn(test: &Test, lines: &Lines, scales: &(Option<Scale>, Option<Scale>)) -> String {
    let name = &test.entry.strategy;
    if lines.returns[0].2.len() < 2 {
        return "<p>It is too short for a line.</p>".into();
    }
    let mut out = String::from("<h3>Return</h3>");
    out += &chart(
        &format!("Return of {name}, of holding and of the index"),
        &format!("return {}", test.number),
        &lines.returns,
        scales.0.as_ref(),
    );
    out += "<h3>How far below its best day</h3>";
    out += &chart(
        &format!("How far {name} and holding were below their best day"),
        &format!("fall {}", test.number),
        &lines.falls,
        scales.1.as_ref(),
    );
    out
}

fn chart(what: &str, id: &str, lines: &[(usize, String, Points)], scale: Option<&Scale>) -> String {
    const CLASSES: [&str; 3] = ["s0", "s1", "s2"];
    let Some(scale) = scale else {
        return String::new();
    };
    let mut rows: BTreeMap<NaiveDate, Vec<String>> = BTreeMap::new();
    for (n, (_, _, points)) in lines.iter().enumerate() {
        for (day, value) in points {
            let empty = || vec![NONE.to_string(); lines.len()];
            rows.entry(*day).or_insert_with(empty)[n] = plain(*value);
        }
    }
    let days: Vec<NaiveDate> = rows.keys().copied().collect();
    // The strategy is drawn last, on top.
    let drawn: Vec<Drawn> = (lines.iter().rev())
        .map(|(class, _, points)| Drawn::new(CLASSES[*class], points.iter().copied()))
        .collect();
    let mut out = frame(what, scale, axis, &days, &drawn, "");
    out += "<p class=\"keys\">";
    for (class, name, _) in lines {
        out += &key(CLASSES[*class], &esc(name));
    }
    out += "</p>";
    let heads: Vec<String> = lines.iter().map(|(_, name, _)| esc(name)).collect();
    let heads: Vec<&str> = heads.iter().map(String::as_str).collect();
    let rows: Vec<(NaiveDate, Vec<String>)> = rows.into_iter().collect();
    out + &as_table(id, &heads, &rows, scale)
}

/// How strong the colour of a month is. The number beside it says the same.
fn heat(pct: f64) -> &'static str {
    match pct {
        p if p >= 6.0 => "g3",
        p if p >= 2.0 => "g2",
        p if p >= 0.005 => "g1",
        p if p <= -6.0 => "l3",
        p if p <= -2.0 => "l2",
        p if p <= -0.005 => "l1",
        _ => "",
    }
}

fn months(years: &[YearReturns]) -> String {
    let mut out = String::from("<h3>Return by month, in percent</h3>");
    if years.is_empty() {
        return out + "<p>Bars of a week can lie in two months, so there are none.</p>";
    }
    out += "<div class=\"scroll\"><table class=\"months\"><thead><tr><th>Year</th>";
    for name in MONTHS {
        let _ = write!(out, "<th>{name}</th>");
    }
    out += "<th>Year</th></tr></thead><tbody>";
    let text = |pct: f64| with_sign(pct).trim_end_matches('%').replace('-', "−");
    for year in years {
        let _ = write!(out, "<tr><td>{}</td>", year.year);
        for month in (1..).take(MONTHS.len()) {
            match year.months.iter().find(|m| m.month == month) {
                Some(m) => {
                    let _ = write!(
                        out,
                        "<td class=\"{}\">{}{}</td>",
                        heat(m.return_pct),
                        text(m.return_pct),
                        if m.whole { "" } else { "*" }
                    );
                }
                None => out += "<td></td>",
            }
        }
        let _ = write!(out, "<td><b>{}</b></td></tr>", text(year.return_pct));
    }
    out += "</tbody></table></div><p class=\"small\">Of the strategy, after costs. The months of a year multiply to the year; they do \
            not add up to it.";
    if years.iter().flat_map(|y| &y.months).any(|m| !m.whole) {
        out += " * The test does not cover every weekday of this month.";
    }
    out + "</p>"
}

fn numbers(test: &Test, curves: Option<&TestCurves>) -> String {
    let entry = &test.entry;
    let mut out = String::new();
    if let Some(curves) = curves {
        let all = [
            Some(&curves.strategy),
            curves.holding.as_ref(),
            curves.index.as_ref(),
        ];
        let all: Vec<&TestCurve> = all.into_iter().flatten().collect();
        out += "<div class=\"scroll\"><table class=\"narrow\"><thead><tr><th></th>";
        for line in &all {
            let _ = write!(out, "<th>{}</th>", esc(&line.name));
        }
        out += "</tr></thead><tbody><tr><td>Return</td>";
        for line in &all {
            let _ = write!(out, "<td>{}</td>", percent(line.return_pct));
        }
        out += "</tr><tr><td>Largest fall</td>";
        for line in &all {
            let _ = write!(out, "<td>{}</td>", plain(line.fall_pct));
        }
        out += "</tr></tbody></table></div>";
        if entry.symbols.len() > 1 || entry.resolution != "1d" {
            out += "<p class=\"small\">The largest fall counts every price, as <code>backtest</code> does. The chart has the end of \
                    each day.</p>";
        }
    }
    out += "<dl class=\"facts\">";
    let mut row = |name: &str, html: String| {
        let _ = write!(out, "<dt>{name}</dt><dd>{html}</dd>");
    };
    if let Some(results) = &entry.results {
        row("Trades closed", results.trades.to_string());
        if let Some(sharpe) = results.sharpe {
            row("Sharpe ratio", esc(&format!("{sharpe:.2}")));
        }
    }
    let by = if entry.by == "mcp" {
        ", by an AI app"
    } else {
        ""
    };
    row("Tested", esc(&format!("{}{by}", when(entry.tested_at))));
    row(
        "Prices",
        esc(&format!(
            "{} to {}, {} bars, {}",
            entry.from, entry.to, entry.resolution, entry.source
        )),
    );
    let symbols: Vec<String> = (entry.symbols.iter())
        .map(|id| crate::cli::report::short(id))
        .collect();
    row("Symbols", esc(&symbols.join(", ")));
    row("Settings", esc(test.settings()));
    row("Size", size(&entry.size));
    row("Costs", esc(&tested::costs(entry)));
    if let Some(cash) = tested::cash(entry) {
        row("Started with", hidden(&cash));
    }
    out + "</dl>"
}

/// A number of shares can be hidden, and a part of the account says nothing about its value.
fn size(size: &str) -> String {
    if size.starts_with(|c: char| c.is_ascii_digit()) && !size.contains('%') {
        format!("{} at a time", hidden(size))
    } else {
        esc(size)
    }
}

fn notes(test: &Test, notes: &[String]) -> String {
    if notes.is_empty() {
        return String::new();
    }
    let lines: String = (notes.iter())
        .map(|note| format!("<li>{}</li>", code(note, without_numbers)))
        .collect();
    format!(
        "<details class=\"more\" data-id=\"notes {}\"><summary>What these numbers do not show</summary><ul>{lines}</ul></details>",
        test.number
    )
}

/// `text` to copy. Its starting cash and number of shares can be hidden.
fn command(text: &str) -> String {
    let mut out = String::from("<div><pre>");
    let mut before = "";
    for (n, word) in text.split(' ').enumerate() {
        if n > 0 {
            out.push(' ');
        }
        let own = before == "--cash" || (before == "--size" && !word.contains('%'));
        out += &if own { hidden(word) } else { esc(word) };
        before = word;
    }
    out + "</pre><button type=\"button\" class=\"copy\">Copy</button></div>"
}

fn when(at: i64) -> String {
    let at = DateTime::from_timestamp(at, 0).unwrap_or_default();
    at.with_timezone(&Local)
        .format("%-d %b %Y, %H:%M")
        .to_string()
}

/// At most `letters` of `text`.
fn cut(text: &str, letters: usize) -> String {
    match text.char_indices().nth(letters) {
        Some((at, _)) => format!("{}…", text[..at].trim_end()),
        None => text.into(),
    }
}

fn list(shelf: &Shelf, opened: Opened) -> String {
    let title = match (opened.first, opened.second) {
        (Some(_), None) => "Put another one beside it",
        (Some(_), Some(_)) => "All saved backtests",
        _ => "Saved backtests",
    };
    let beside = opened.first.filter(|_| opened.second.is_none());
    let mut out = format!(
        "<section class=\"wrap piece\"><h2>{title}</h2><div class=\"scroll\"><table class=\"shares saved\"><thead><tr><th>Strategy</th>\
         <th>Return</th><th>Holding</th><th>Points apart</th><th>Largest fall</th><th>Trades</th><th>Luck check</th></tr></thead><tbody>"
    );
    let lines = shelf.lines();
    for line in lines.iter().take(SHOWN) {
        out += &match line {
            [one] => one_line(one, beside),
            several => grid_line(several),
        };
    }
    out += "</tbody></table></div><p class=\"small\">The newest first, never the best one first. As in <code>stockwise tested</code>, \
            after costs.";
    if let Some(left @ 1..) = lines.len().checked_sub(SHOWN) {
        let _ = write!(
            out,
            " Not shown: {left} older. <code>stockwise tested --all</code> lists them."
        );
    }
    if shelf.unreadable > 0 {
        let _ = write!(
            out,
            " Left out: {} line{} that cannot be read, because of damage or a newer StockWise.",
            shelf.unreadable,
            if shelf.unreadable == 1 { "" } else { "s" }
        );
    }
    out + "</p></section>"
}

fn about(test: &Test) -> String {
    let entry = &test.entry;
    format!(
        "<small>{}</small><small>{}, {} to {}</small><small>tested {}</small>",
        esc(&cut(test.settings(), LETTERS)),
        esc(&test.on()),
        esc(&entry.from),
        esc(&entry.to),
        esc(&when(entry.tested_at))
    )
}

fn one_line(test: &Test, beside: Option<usize>) -> String {
    let entry = &test.entry;
    let number = test.number;
    let name = esc(&entry.strategy);
    let open = Opened {
        first: Some(beside.unwrap_or(number)),
        second: beside.map(|_| number),
    };
    let link = if beside == Some(number) {
        format!("<b>{name}</b> <small>open above</small>")
    } else {
        format!("<a href=\"{}\">{name}</a>", esc(&open.address()))
    };
    let cells = match &entry.results {
        None => "<td colspan=\"6\" class=\"sums\">results not kept</td>".into(),
        Some(results) => {
            let gap = results.hold_pct.map_or_else(
                || NONE.into(),
                |hold| {
                    let gap = apart(results.return_pct, hold);
                    signed(gap, &format!("{:.2}", gap.abs()))
                },
            );
            format!(
                "<td>{}</td><td>{}</td><td>{gap}</td><td>{}</td><td>{}</td><td>{}</td>",
                percent(results.return_pct),
                results
                    .hold_pct
                    .map_or_else(|| NONE.into(), |hold| of(Some(hold))),
                results.drawdown_pct.map_or_else(|| NONE.into(), plain),
                results.trades,
                luck(results)
            )
        }
    };
    format!("<tr><td>{link}{}</td>{cells}</tr>", about(test))
}

fn luck(results: &TestResults) -> String {
    match results.pbo {
        Some(pbo) if pbo >= LUCK_PBO => format!("{:.0}%, probably luck", pbo * 100.0),
        Some(pbo) => format!("{:.0}%", pbo * 100.0),
        None if results.drawdown_pct.is_some() => "not checked".into(),
        // An older line does not say it.
        None => NONE.into(),
    }
}

/// The tests of one grid. The best one is not named, because the best of many looks good by luck.
fn grid_line(tests: &[Test]) -> String {
    let first = &tests[0];
    let entry = &first.entry;
    let settings: BTreeSet<&str> = tests
        .iter()
        .map(|t| t.entry.settings_hash.as_str())
        .collect();
    let returns = tests.iter().filter_map(|t| t.entry.results.as_ref());
    let returns: Vec<f64> = returns.map(|r| r.return_pct).collect();
    let low = returns.iter().copied().reduce(f64::min);
    let high = returns.iter().copied().reduce(f64::max);
    let hold = entry.results.as_ref().and_then(|r| r.hold_pct);
    let range = low.zip(high).map_or_else(
        || "results not kept".into(),
        |(low, high)| format!("{} to<br>{}", percent(low), percent(high)),
    );
    format!(
        "<tr><td><b>{}</b><small>{} settings tried in one go</small><small>{}, {} to {}</small><small>tested {}</small></td>\
         <td>{range}</td><td>{}</td><td>{NONE}</td><td>{NONE}</td><td>{NONE}</td><td>{NONE}</td></tr>",
        esc(&entry.strategy),
        settings.len(),
        esc(&first.on()),
        esc(&entry.from),
        esc(&entry.to),
        esc(&when(entry.tested_at)),
        hold.map_or_else(|| NONE.into(), |hold| of(Some(hold)))
    )
}

#[cfg(test)]
#[path = "backtests_tests.rs"]
pub(crate) mod tests;
