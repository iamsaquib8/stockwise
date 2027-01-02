//! The paper strategies as finished HTML.

use super::chart::{Line as Drawn, Scale, as_table, frame, key};
use super::facts::View;
use super::list::Later;
use super::page::{change, esc, hidden, markets, signed, told, without_numbers};
use super::share::{step_for, thin};
use super::share_page::{DASH, long};
use super::strategies::{Desk, Kept, Start, Studied, made};
use crate::cli::monthly::{Measured, Part};
use crate::cli::paper_trades::Row;
use crate::cli::report::short;
use crate::cli::returns::show::yearly;
use crate::cli::run_compare::{Comparison, Market, Trade};
use chrono::NaiveDate;
use rust_decimal::Decimal;
use rust_decimal::prelude::FromPrimitive;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use stockwise_engine::insights::money;
use stockwise_engine::verdict::Verdict;
use stockwise_types::{Currency, Side};

/// What is said where a number is still being worked out.
const SOON: &str = "…";
/// Lines on one chart, as many as there are colours that everybody can tell apart.
const LINES: usize = 3;
const CLASSES: [&str; LINES] = ["s0", "s1", "s2"];
/// Trades in one table.
const SHOWN: usize = 100;
/// Symbols that are named before "and 40 more".
const NAMED: usize = 12;
/// No market stays closed for longer.
const OLD_DAYS: i64 = 6;

/// What the page is made of.
pub(super) struct Seen<'a> {
    pub view: &'a View,
    pub desk: &'a Result<Desk, String>,
    pub studied: &'a Later<Studied>,
    /// Why `studied` is from before.
    pub older: Option<&'a str>,
    pub today: NaiveDate,
}

impl Seen<'_> {
    fn known(&self) -> Option<&Studied> {
        match self.studied {
            Later::Known(studied) => Some(studied),
            _ => None,
        }
    }

    /// The command that says the same, to copy.
    fn command(&self, what: &str) -> String {
        let account = self.view.account.as_ref();
        let account = account.map_or_else(String::new, |name| format!(" --account {}", word(name)));
        format!(
            "<div><pre>stockwise {}</pre><button type=\"button\" class=\"copy\">Copy</button></div>",
            esc(&format!("{what}{account}"))
        )
    }

    /// Says when numbers are still to come, or are not those of now.
    fn state(&self) -> String {
        match (self.studied, self.older) {
            (Later::Asking, _) => {
                "<p class=\"small\">The results are being worked out with the newest prices.</p>\
                                   <span data-waiting hidden></span>"
                    .into()
            }
            (Later::Failed(why), _) => format!(
                "<p class=\"small\">The results are not known now: {}.</p>",
                told(why)
            ),
            (Later::Known(_), Some(why)) => format!(
                "<p class=\"small\">These results are from before. They could not be worked out again: {}.</p>",
                told(why)
            ),
            (Later::Known(_), None) => String::new(),
        }
    }
}

/// `text` as one word of a command line.
fn word(text: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/');
    if !text.is_empty() && text.chars().all(plain) {
        text.into()
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

/// `+1.23%` with its arrow, as the commands round it.
fn percent(value: f64) -> String {
    let text = format!("{:.2}%", value.abs());
    signed(rounded(value), &text)
}

fn rounded(value: f64) -> Decimal {
    Decimal::from_f64(value).unwrap_or_default().round_dp(2)
}

pub(super) fn plain(value: f64) -> String {
    let sign = match rounded(value) {
        v if v.is_zero() => "",
        v if v.is_sign_negative() => "−",
        _ => "",
    };
    format!("{sign}{:.2}%", value.abs())
}

fn of(value: Option<f64>) -> String {
    value.map_or_else(|| DASH.into(), percent)
}

/// How many points `own` is ahead of `other`, in words.
fn points(own: f64, other: f64) -> String {
    let gap = rounded(own - other);
    match gap {
        gap if gap.is_zero() => "level with".into(),
        gap if gap.is_sign_negative() => format!("{:.2} points behind", gap.abs()),
        gap => format!("{gap:.2} points ahead of"),
    }
}

fn verdict(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Ahead => "ahead of the index",
        Verdict::Behind => "behind the index",
        Verdict::TooEarly => "too early to tell",
    }
}

/// What a refresh of the list replaces.
pub(super) fn list(seen: &Seen<'_>) -> String {
    let mut out = markets(seen.view);
    let desk = match seen.desk {
        Ok(desk) => desk,
        Err(why) => {
            let _ = write!(
                out,
                "<div class=\"lead\"><h1>Your paper strategies cannot be read.</h1><p>{}.</p></div></div></div>",
                told(why)
            );
            return out;
        }
    };
    let (title, detail) = headline(desk, seen.known());
    let _ = write!(
        out,
        "<div class=\"lead\"><h1>{}</h1><p>{}</p></div></div></div>",
        esc(&title),
        esc(&detail)
    );
    if desk.strategies.is_empty() {
        out += "<section class=\"wrap piece\"><p>A strategy on paper decides with real prices and made-up money. This one starts a built-in rule:</p>";
        out += &seen.command("run sma-cross --symbols AAPL --once");
        return out + "</section>";
    }
    out += "<section class=\"wrap piece\"><h2>All strategies <em>Paper money</em></h2>";
    out += &table(desk, seen.known(), matches!(seen.studied, Later::Asking));
    out += &seen.state();
    out += "<p class=\"small\">Percent of the money that a strategy used at most, after charges and with dividends, as in \
            <code>stockwise report</code>. Its index began with the same money on the same day.</p></section>";
    if let Some(studied) = seen.known() {
        out += &together(studied);
    }
    out += "<section class=\"wrap piece\"><h2>Is a strategy behind with its days?</h2>\
            <p>This looks for days that a strategy missed:</p>";
    out += &seen.command("run --status");
    out + "</section>"
}

/// The answer and what goes with it.
fn headline(desk: &Desk, studied: Option<&Studied>) -> (String, String) {
    let paper = "Paper money, never added to your holdings.";
    let count = desk.strategies.len();
    let have = match count {
        0 => return ("No strategy has run on paper yet.".into(), paper.into()),
        1 => "1 strategy runs or ran on paper.".to_string(),
        n => format!("{n} strategies run or ran on paper."),
    };
    let Some(studied) = studied else {
        return (have, paper.into());
    };
    let parts = || studied.parts.iter().filter_map(|p| p.measured.as_ref());
    let compared: Vec<(f64, f64)> = parts()
        .map(made)
        .filter_map(|(own, index)| own.zip(index))
        .collect();
    let ahead = compared
        .iter()
        .filter(|(own, index)| rounded(own - index) > Decimal::ZERO)
        .count();
    // A strategy with two currencies has two results.
    let what = if studied.parts.len() == count {
        ("paper strategy", "paper strategies")
    } else {
        ("paper result", "paper results")
    };
    let title = match (ahead, compared.len()) {
        (_, 0) => have,
        (0, 1) => format!("Your {} is not ahead of its index so far.", what.0),
        (_, 1) => format!("Your {} is ahead of its index so far.", what.0),
        (0, n) => format!("None of your {n} {} is ahead of its index so far.", what.1),
        (1, n) => format!("1 of {n} {} is ahead of its index so far.", what.1),
        (a, n) => format!("{a} of {n} {} are ahead of their index so far.", what.1),
    };
    let mut detail = paper.to_string();
    match studied.parts.len() - compared.len() {
        0 => {}
        1 => detail += " 1 has no result to compare yet.",
        n => {
            let _ = write!(detail, " {n} have no result to compare yet.");
        }
    }
    if !compared.is_empty() && parts().all(|m| m.verdict.verdict == Verdict::TooEarly) {
        detail += if compared.len() == 1 {
            " It is too early to tell whether that is more than luck."
        } else {
            " For all of them it is too early to tell whether that is more than luck."
        };
    }
    (title, detail)
}

fn table(desk: &Desk, studied: Option<&Studied>, asking: bool) -> String {
    let mut out = String::from(
        "<div class=\"scroll\"><table class=\"shares strategies\"><thead><tr><th>Strategy</th><th>Since</th><th>On paper</th>\
         <th>Its index</th><th>Points apart</th><th>Verdict</th><th>Last on</th></tr></thead><tbody>",
    );
    for kept in &desk.strategies {
        let last = match &kept.start {
            Some(start) if start.on_now => "on now".into(),
            Some(start) => long(start.last_on),
            None => DASH.into(),
        };
        let paused = kept
            .paused_since
            .map_or("", |_| " <span class=\"over\">paused</span>");
        let mut row = |title: &str, cells: &str| {
            let _ = write!(
                out,
                "<tr><td><a href=\"paper?n={}\">{}</a>{paused}</td>{cells}<td>{last}</td></tr>",
                kept.number,
                esc(title)
            );
        };
        let parts: Vec<&Part> = studied
            .iter()
            .flat_map(|known| known.of(&kept.name))
            .collect();
        for part in &parts {
            let cells = match (&part.measured, &part.empty) {
                (Some(measured), _) => measured_cells(measured),
                (None, said) => format!(
                    "<td colspan=\"5\" class=\"sums\">{}</td>",
                    without_numbers(said.as_deref().unwrap_or(DASH))
                ),
            };
            row(&part.title, &cells);
        }
        if parts.is_empty() {
            let text = if asking { SOON } else { DASH };
            row(&kept.name, &format!("<td>{text}</td>").repeat(5));
        }
    }
    out + "</tbody></table></div>"
}

fn measured_cells(measured: &Measured) -> String {
    let (own, index) = made(measured);
    let gap = own.zip(index).map_or_else(
        || DASH.into(),
        |(own, index)| signed(rounded(own - index), &format!("{:.2}", (own - index).abs())),
    );
    format!(
        "<td>{}</td><td>{}</td><td>{}</td><td>{gap}</td><td>{}</td>",
        measured.returns.first_day.map_or_else(|| DASH.into(), long),
        of(own),
        of(index),
        verdict(measured.verdict.verdict)
    )
}

/// The returns of the first strategies on one scale.
fn together(studied: &Studied) -> String {
    let all: Vec<(&str, &Measured)> = studied
        .parts
        .iter()
        .filter_map(|part| Some((part.title.as_str(), part.measured.as_ref()?)))
        .filter(|(_, m)| m.days.len() > 1 && !m.returns.is_unknown())
        .collect();
    // One alone has its own page, with its index.
    if all.len() < 2 {
        return String::new();
    }
    let shown = &all[..all.len().min(LINES)];
    let longest = shown.iter().map(|(_, m)| m.days.len()).max().unwrap_or(0);
    let step = step_for(longest);
    let lines: Vec<Vec<(NaiveDate, f64)>> = shown
        .iter()
        .map(|(_, m)| {
            let days: Vec<_> = (m.days.iter())
                .map(|d| (d.day, (d.growth - 1.0) * 100.0))
                .collect();
            thin(&days, step, |d| d.0)
        })
        .collect();
    let Some(scale) = Scale::new(lines.iter().flatten().copied()) else {
        return String::new();
    };
    let mut rows: BTreeMap<NaiveDate, Vec<String>> = BTreeMap::new();
    for (n, line) in lines.iter().enumerate() {
        for (day, value) in line {
            let cells = rows
                .entry(*day)
                .or_insert_with(|| vec!["–".into(); lines.len()]);
            cells[n] = plain(*value);
        }
    }
    let days: Vec<NaiveDate> = rows.keys().copied().collect();
    let drawn: Vec<Drawn> = lines
        .iter()
        .zip(CLASSES)
        .rev()
        .map(|(line, class)| Drawn::new(class, line.iter().copied()))
        .collect();
    let mut out = String::from(
        "<section class=\"wrap piece\"><h2>All on one scale <em>Paper money</em></h2>",
    );
    out += &frame(
        "Return of your paper strategies",
        &scale,
        axis,
        &days,
        &drawn,
        "",
    );
    out += "<p class=\"keys\">";
    for ((name, _), class) in shown.iter().zip(CLASSES) {
        out += &key(class, &esc(name));
    }
    out += "</p><p class=\"small\">Each begins at 0% on its own first day, so a later one had another market.";
    if all.len() > shown.len() {
        let _ = write!(
            out,
            " These are the first {LINES} of {}. Each has a chart of its own.",
            all.len()
        );
    }
    out += "</p>";
    let heads: Vec<String> = shown.iter().map(|(name, _)| esc(name)).collect();
    let heads: Vec<&str> = heads.iter().map(String::as_str).collect();
    let rows: Vec<(NaiveDate, Vec<String>)> = rows.into_iter().collect();
    out + &as_table("strategies", &heads, &rows, &scale) + "</section>"
}

/// A number beside a chart.
fn axis(level: f64) -> String {
    let text = format!("{:.2}", level.abs());
    let text = text.trim_end_matches('0').trim_end_matches('.');
    let sign = if level < 0.0 && text != "0" {
        "−"
    } else {
        ""
    };
    format!("{sign}{text}%")
}

/// What is left of a strategy that is no longer in the account.
pub(super) fn gone(view: &View) -> String {
    markets(view)
        + "<div class=\"lead\"><p class=\"back\"><a href=\"paper\">Paper</a></p><h1>This strategy is no longer in your \
           paper account.</h1></div></div></div>"
}

/// What a refresh of the page of one strategy replaces.
pub(super) fn one(seen: &Seen<'_>, kept: &Kept) -> String {
    let parts: Vec<&Part> = seen
        .known()
        .iter()
        .flat_map(|known| known.of(&kept.name))
        .collect();
    let mut out = markets(seen.view);
    let _ = write!(
        out,
        "<div class=\"lead\"><p class=\"back\"><a href=\"paper\">Paper</a></p><h1>{}</h1><p>Paper money. {}</p></div></div></div>",
        esc(&answer(kept, &parts)),
        about(kept)
    );
    let state = seen.state();
    if !state.is_empty() {
        let _ = write!(out, "<section class=\"wrap piece\">{state}</section>");
    }
    for part in parts {
        out += &against_index(seen, part);
    }
    out += &against_backtest(seen, kept);
    out + &trades(seen, kept)
}

fn answer(kept: &Kept, parts: &[&Part]) -> String {
    let said: Vec<String> = parts
        .iter()
        .filter_map(|part| {
            let name = &part.title;
            Some(match made(part.measured.as_ref()?) {
                (Some(own), Some(index)) => {
                    format!("{name} is {} its index so far.", points(own, index))
                }
                (Some(own), None) => format!("{name} made {} on paper so far.", plain(own)),
                _ => return None,
            })
        })
        .collect();
    if said.is_empty() {
        format!("{} on paper", kept.name)
    } else {
        said.join(" ")
    }
}

/// What it is and when it was on, as HTML.
fn about(kept: &Kept) -> String {
    let Some(start) = &kept.start else {
        return "Its settings were not saved, as in old versions.".into();
    };
    let what = match (start.screen, start.basket) {
        (true, _) => "A basket that chooses from a list of",
        (_, true) => "A basket of",
        _ => "On",
    };
    let count = start.symbols.len();
    let s = if count == 1 { "symbol" } else { "symbols" };
    let mut out = format!(
        "{what} {count} {s}: {}. It decides on {} prices. ",
        esc(&names(start)),
        match start.resolution.as_str() {
            "1d" => "daily".into(),
            "1w" => "weekly".into(),
            other => esc(other),
        }
    );
    out += &match (start.on_now, start.once) {
        (true, _) => "It is on now.".to_string(),
        (_, true) => format!(
            "Its last <code>run --once</code> was on {}.",
            long(start.last_on)
        ),
        _ => format!("It last ran on {}.", long(start.last_on)),
    };
    if let Some(decided) = &start.decided {
        let _ = write!(out, " The newest day it decided on is {}.", esc(decided));
    }
    if let Some(since) = kept.paused_since {
        let _ = write!(out, " It is paused since {}: it buys nothing.", long(since));
    }
    out
}

fn names(start: &Start) -> String {
    let named: Vec<String> = start.symbols.iter().take(NAMED).map(|s| short(s)).collect();
    match start.symbols.len() - named.len() {
        0 => named.join(", "),
        more => format!("{} and {more} more", named.join(", ")),
    }
}

fn notes(id: &str, title: &str, notes: &[String]) -> String {
    if notes.is_empty() {
        return String::new();
    }
    let lines: String = notes
        .iter()
        .map(|note| format!("<li>{}</li>", code(note, without_numbers)))
        .collect();
    format!(
        "<details class=\"more\" data-id=\"{}\"><summary>{title}</summary><ul>{lines}</ul></details>",
        esc(id)
    )
}

fn against_index(seen: &Seen<'_>, part: &Part) -> String {
    let title = esc(&part.title);
    let mut out = format!(
        "<section class=\"wrap piece\"><h2>{title} against its index <em>Paper money</em></h2>"
    );
    let Some(measured) = &part.measured else {
        let said = part.empty.as_deref().unwrap_or(DASH);
        return out + &format!("<p>{}</p></section>", without_numbers(said));
    };
    let (own, index) = made(measured);
    let r = &measured.returns;
    let _ = write!(
        out,
        "<p class=\"answer\">Verdict: {}.</p><p>{}</p>",
        verdict(measured.verdict.verdict),
        esc(&measured.verdict.why)
    );
    if (seen.today - r.as_of).num_days() > OLD_DAYS {
        let _ = write!(
            out,
            "<p><strong>These numbers are old:</strong> the newest closing price is of {}.</p>",
            long(r.as_of)
        );
    }
    if let Some(why) = part.unsure.iter().find(|n| n.starts_with("No comparison")) {
        let _ = write!(out, "<p>{}</p>", without_numbers(why));
    }
    out += "<div class=\"two\"><div>";
    out += &curve(part, measured);
    out += "</div><div>";
    out += &numbers(part, measured, (own, index));
    out += "</div></div>";
    out += &notes(
        &format!("unsure {}", part.title),
        "What is not certain",
        &part.unsure,
    );
    out += &notes(
        &format!("about {}", part.title),
        "How this is counted",
        &part.about,
    );
    out += &seen.command(&format!("report --month {}", r.as_of.format("%Y-%m")));
    out + "</section>"
}

fn curve(part: &Part, measured: &Measured) -> String {
    let days = &measured.days;
    if days.len() < 2 || measured.returns.is_unknown() {
        return "<p>There are too few closing prices for a line yet.</p>".into();
    }
    let step = step_for(days.len());
    let pct = |growth: f64| (growth - 1.0) * 100.0;
    let all: Vec<(NaiveDate, f64, Option<f64>)> = days
        .iter()
        .map(|d| (d.day, pct(d.growth), d.index_growth.map(pct)))
        .collect();
    let all = thin(&all, step, |d| d.0);
    let own = || all.iter().map(|d| (d.0, d.1));
    let index = || all.iter().filter_map(|d| Some((d.0, d.2?)));
    let Some(scale) = Scale::new(own().chain(index())) else {
        return String::new();
    };
    let on: Vec<NaiveDate> = all.iter().map(|d| d.0).collect();
    let mut out = frame(
        &format!("Return of {} on paper and of its index", part.title),
        &scale,
        axis,
        &on,
        &[Drawn::new("s1", index()), Drawn::new("s0", own())],
        "",
    );
    out += "<p class=\"keys\">";
    out += &key("s0", "On paper");
    let has_index = index().next().is_some();
    if has_index {
        out += &key("s1", &esc(part.index.as_deref().unwrap_or("Index")));
    }
    out += "</p>";
    let rows: Vec<(NaiveDate, Vec<String>)> = all
        .iter()
        .map(|d| {
            let mut cells = vec![plain(d.1)];
            if has_index {
                cells.push(d.2.map_or_else(|| DASH.into(), plain));
            }
            (d.0, cells)
        })
        .collect();
    let heads = ["On paper", "Index"];
    let heads = &heads[..if has_index { 2 } else { 1 }];
    out + &as_table(&format!("curve {}", esc(&part.title)), heads, &rows, &scale)
}

fn numbers(part: &Part, measured: &Measured, (own, index): (Option<f64>, Option<f64>)) -> String {
    let r = &measured.returns;
    let currency = measured.currency;
    let mut out = format!(
        "<table class=\"narrow\"><thead><tr><th></th><th>On paper</th><th>{}</th></tr></thead><tbody>",
        esc(part.index.as_deref().unwrap_or("Index"))
    );
    let mut row = |label: &str, own: String, index: String| {
        let _ = write!(
            out,
            "<tr><td>{}</td><td>{own}</td><td>{index}</td></tr>",
            esc(label)
        );
    };
    let since = r
        .first_day
        .map_or_else(|| "Since it began".into(), |d| format!("Since {}", long(d)));
    row(&since, of(own), of(index));
    if let Some(month) = &r.month {
        row(
            &format!("In {}", month.from.format("%B %Y")),
            percent(month.change * 100.0),
            of(month.index.map(|change| change * 100.0)),
        );
    }
    let rate = r
        .index
        .as_ref()
        .map_or_else(|| DASH.into(), |i| yearly(&i.yearly));
    if !r.is_unknown() {
        row("Yearly return", yearly(&r.yearly), rate);
        row(
            "Profit after charges",
            change(r.profit, currency),
            r.index
                .as_ref()
                .map_or_else(|| DASH.into(), |i| change(i.profit, currency)),
        );
        let amount = |amount: Decimal| hidden(&money(amount, currency));
        if let Some(own) = r.set_aside {
            row("Money it used at most", amount(own), amount(own));
        }
        row("Dividends in it", amount(r.dividends), String::new());
        row("Charges", amount(r.charges), String::new());
    }
    row("Trades", r.trades.to_string(), String::new());
    if let Some((on, off)) = measured.on_and_off {
        row(
            "Market days on and off",
            format!("{on} and {off}"),
            String::new(),
        );
    }
    out += "</tbody></table>";
    let _ = write!(
        out,
        "<p class=\"small\">Up to {}, in {}.</p>",
        long(r.as_of),
        currency.code()
    );
    out
}

fn against_backtest(seen: &Seen<'_>, kept: &Kept) -> String {
    let mut out = String::from(
        "<section class=\"wrap piece\"><h2>How far is it from its backtest? <em>Paper money</em></h2>",
    );
    match (
        seen.known().and_then(|known| known.drifts.get(&kept.name)),
        seen.studied,
    ) {
        (Some(Ok((comparison, prices))), _) => out += &drift(comparison, prices),
        (Some(Err(why)), _) => {
            let _ = write!(
                out,
                "<p>Not compared: {}. This command loads and saves the prices it needs:</p>",
                code(why.trim_end_matches('.'), without_numbers)
            );
        }
        (None, Later::Asking) => out += "<p>Its days are being repeated as a backtest.</p>",
        (None, _) => out += "<p>Not known now.</p>",
    }
    out += &seen.command(&format!("compare {}", word(&kept.name)));
    out + "</section>"
}

fn drift(comparison: &Comparison, prices: &[String]) -> String {
    let c = comparison;
    let mut out = format!(
        "<p>{} to {}. <code>run</code> was started {} and was on for {} of {} bars.</p>",
        esc(&c.from),
        esc(&c.to),
        match c.starts {
            1 => "once".into(),
            n => format!("{n} times"),
        },
        c.bars_traded,
        c.bars
    );
    for market in &c.markets {
        out += &market_html(market, c.markets.len() > 1);
    }
    out += "<p class=\"small\">These percents are of the whole paper account at the start, as in <code>stockwise compare</code>. \
            Both are simulations, and neither predicts later results.</p>";
    let all: Vec<String> = c.notes.iter().chain(prices).cloned().collect();
    out + &notes("drift", "What changes this comparison", &all)
}

fn market_html(market: &Market, several: bool) -> String {
    let (run, tested, currency) = (&market.run, &market.backtest, market.currency);
    let mut out = String::new();
    if several {
        let symbols: Vec<String> = market.symbols.iter().map(|s| short(s)).collect();
        let _ = write!(
            out,
            "<h3>{}, in {}</h3>",
            esc(&symbols.join(", ")),
            currency.code()
        );
    }
    let gap = run.return_pct - tested.return_pct;
    let charges = |amount: Decimal| hidden(&money(amount, currency));
    let _ = write!(
        out,
        "<p class=\"answer\">On paper {}, in the backtest {}.</p>\
         <table class=\"narrow\"><thead><tr><th></th><th>On paper</th><th>Backtest</th><th>Apart</th></tr></thead><tbody>\
         <tr><td>Return</td><td>{}</td><td>{}</td><td>{}</td></tr>\
         <tr><td>Trades</td><td>{}</td><td>{}</td><td>{}</td></tr>\
         <tr><td>Charges</td><td>{}</td><td>{}</td><td></td></tr></tbody></table>",
        plain(run.return_pct),
        plain(tested.return_pct),
        percent(run.return_pct),
        percent(tested.return_pct),
        signed(rounded(gap), &format!("{:.2}", gap.abs())),
        run.trades,
        tested.trades,
        run.trades.abs_diff(tested.trades),
        charges(run.charges),
        charges(tested.charges),
    );
    if let Some(few) = &market.too_few_trades {
        let _ = write!(out, "<p><strong>{}</strong></p>", code(few, esc));
    }
    let different = match market.different_quantity {
        0 => String::new(),
        n => format!(", {n} of them with another quantity"),
    };
    let _ = write!(
        out,
        "<p>Both made {} of these trades{different}.</p>",
        market.in_both
    );
    let code = currency.code();
    out += &only(
        &format!("only run {code}"),
        "Only on paper",
        &market.only_run,
        currency,
    );
    out + &only(
        &format!("only backtest {code}"),
        "Only in the backtest",
        &market.only_backtest,
        currency,
    )
}

/// `text` with what is between backticks as code, and each part made safe by `safe`.
fn code(text: &str, safe: impl Fn(&str) -> String) -> String {
    let parts = text.split('`').enumerate();
    parts
        .map(|(n, part)| match n % 2 {
            0 => safe(part),
            _ => format!("<code>{}</code>", safe(part)),
        })
        .collect()
}

fn side(side: Side) -> &'static str {
    match side {
        Side::Buy => "Buy",
        Side::Sell => "Sell",
    }
}

/// The trades that only one of them made.
fn only(id: &str, title: &str, trades: &[Trade], currency: Currency) -> String {
    if trades.is_empty() {
        return format!("<p>{title}: none.</p>");
    }
    let mut out = format!(
        "<details class=\"more\" data-id=\"{id}\"><summary>{title}: {}</summary><div class=\"scroll\"><table class=\"words\">\
         <thead><tr><th>Decided on</th><th>Share</th><th>Trade</th><th>Why the strategy asked</th><th>Why the other did not</th></tr></thead><tbody>",
        trades.len()
    );
    for trade in trades.iter().rev().take(SHOWN) {
        let _ = write!(
            out,
            "<tr><td>{}</td><td>{}</td><td>{} {} at {}</td><td>{}</td><td>{}</td></tr>",
            esc(&trade.signal),
            esc(&short(&trade.symbol)),
            side(trade.side),
            hidden(&trade.qty.normalize().to_string()),
            hidden(&super::share::shown(trade.price, Some(currency))),
            esc(trade.signal_reason.as_deref().unwrap_or(DASH)),
            code(trade.reason.as_deref().unwrap_or(DASH), without_numbers)
        );
    }
    out += "</tbody></table></div>";
    out += &more(trades.len());
    out + "</details>"
}

fn more(count: usize) -> String {
    match count.checked_sub(SHOWN).filter(|n| *n > 0) {
        Some(n) => {
            format!("<p class=\"small\">and {n} older ones, which the command below shows</p>")
        }
        None => String::new(),
    }
}

fn trades(seen: &Seen<'_>, kept: &Kept) -> String {
    let mut out = String::from(
        "<section class=\"wrap piece\"><h2>Its trades, and why it made them <em>Paper money</em></h2>",
    );
    if kept.trades.is_empty() {
        return out + "<p>It has not traded yet.</p></section>";
    }
    out += "<div class=\"scroll\"><table class=\"words trades\"><thead><tr><th>Share</th><th>First trade</th><th>Last trade</th>\
            <th>Quantity</th><th>In at</th><th>Out at</th><th>Result</th><th>Why</th></tr></thead><tbody>";
    for row in kept.trades.iter().take(SHOWN) {
        out += &trade(seen.view, row);
    }
    out += "</tbody></table></div>";
    out += &more(kept.trades.len());
    if kept.trades.iter().any(|row| row.shared) {
        out += "<p class=\"small\">Shared: more than one traded this share at the same time, and the account does not say \
                whose shares were sold.</p>";
    }
    out += &seen.command(&format!("order trades --strategy {}", word(&kept.name)));
    out + "</section>"
}

/// Each reason once, in the order in which it first came. A basket has the same one at every rebalance.
fn reasons(all: &[String]) -> String {
    let mut each: Vec<(&str, usize)> = Vec::new();
    for why in all {
        match each.iter_mut().find(|(known, _)| known == why) {
            Some((_, count)) => *count += 1,
            None => each.push((why, 1)),
        }
    }
    let each = each.into_iter().map(|(why, count)| match count {
        1 => esc(why),
        n => format!("{} ({n} times)", esc(why)),
    });
    each.collect::<Vec<_>>().join("; ")
}

fn trade(view: &View, row: &Row) -> String {
    let symbol = esc(&row.symbol);
    let share = view.shares.iter().find(|share| share.symbol == row.symbol);
    let share = share.map_or_else(
        || symbol.clone(),
        |share| format!("<a href=\"share?n={}\">{symbol}</a>", share.number),
    );
    let mut marks: Vec<&str> = Vec::new();
    marks.extend((row.side == "short").then_some("sold first"));
    marks.extend(match row.status {
        "open" => Some("still held"),
        "part_closed" => Some("part of one still held"),
        _ => None,
    });
    marks.extend(row.shared.then_some("shared"));
    let marks = if marks.is_empty() {
        String::new()
    } else {
        format!("<small>{}</small>", marks.join(", "))
    };
    let price = |price: Option<Decimal>| {
        price.map_or_else(
            || "–".into(),
            |price| hidden(&super::share::shown(price, Some(row.of))),
        )
    };
    let result = row.result.map_or_else(
        || "–".into(),
        |result| {
            let pct = row.result_pct.map_or_else(String::new, |pct| {
                format!(
                    "<small>{}</small>",
                    signed(pct, &format!("{:.2}%", pct.abs()))
                )
            });
            format!("{}{pct}", change(result, row.of))
        },
    );
    let mut why = reasons(&row.reasons);
    if why.is_empty() {
        why = DASH.into();
    }
    for note in &row.notes {
        let _ = write!(why, "<small>Your note: {}</small>", told(note));
    }
    format!(
        "<tr><td>{share}{marks}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{result}</td><td>{why}</td></tr>",
        long(row.first_day),
        row.last_day.map_or_else(|| "–".into(), long),
        hidden(&row.quantity.to_string()),
        price(row.entry_price),
        price(row.exit_price),
    )
}
