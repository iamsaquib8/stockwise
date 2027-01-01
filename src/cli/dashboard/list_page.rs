//! The list of holdings as finished HTML.

use super::chart::{Line as Drawn, Scale, as_table, frame, key};
use super::facts::{Share, View};
use super::list::{By, Earned, LINES, Later, Line, Listed, lines, weights, worth};
use super::page::{esc, hidden, markets, signed, told};
use super::share::{Step, shown, step_for, thin};
use super::share_page::{DASH, long};
use crate::cli::returns::{Report, show};
use chrono::NaiveDate;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::fmt::Write as _;
use stockwise_engine::insights::{money, share_text};
use stockwise_engine::returns::DayValue;
use stockwise_types::Currency;

/// What is said where a number is still being worked out.
const SOON: &str = "…";

/// What a refresh of the list replaces.
pub(super) fn holdings(view: &View, asked: Listed, earned: &Earned) -> String {
    let count = view.shares.iter().filter(|s| s.held.is_some()).count();
    let report = match earned {
        Earned::Later(Later::Known(report)) | Earned::Older(report, _) => Some(&**report),
        _ => None,
    };
    let (title, detail) = headline(count, report);
    let mut out = markets(view);
    let _ = write!(
        out,
        "<div class=\"lead\"><h1>{}</h1><p>{}</p></div></div></div>",
        told(&title),
        detail
    );
    if count == 0 {
        out += "<section class=\"wrap piece\"><p>Import your broker's file, or add <code>[[lots]]</code> to stockwise.toml.</p>\
                <div><pre>stockwise holdings import holdings.xlsx --broker groww</pre><button type=\"button\" class=\"copy\">Copy</button></div></section>";
    } else {
        out += "<section class=\"wrap piece\"><h2>All holdings</h2>";
        out += &table(view, asked, earned, report);
        out += &about(earned, report);
        out += "</section>";
        out += &weights_html(view, asked);
        if let Some(report) = report {
            out += &curves(report);
        }
    }
    out += &paper_only(view);
    if matches!(earned, Earned::Later(Later::Asking)) && count > 0 {
        out += "<span data-waiting hidden></span>";
    }
    out
}

/// The answer as text, and what goes with it as HTML.
fn headline(count: usize, report: Option<&Report>) -> (String, String) {
    let held = match count {
        0 => "No holdings yet.".to_string(),
        1 => "You hold 1 share.".into(),
        n => format!("You hold {n} different shares."),
    };
    let open = "Open one to see its price over time, with your own trades on it.";
    let Some(returns) = report.map(|r| &r.returns).filter(|r| !r.is_unknown()) else {
        return (held, open.into());
    };
    let Some(index) = &returns.index else {
        return (held, open.into());
    };
    let ahead = returns.profit - index.profit;
    let inr = |amount: Decimal| money(amount.abs(), Currency::INR);
    let title = format!(
        "So far your shares in India made {} {} than the same money in the index.",
        inr(ahead),
        if ahead.is_sign_negative() {
            "less"
        } else {
            "more"
        }
    );
    let profit = |amount: Decimal| {
        let sign = if amount.is_sign_negative() { "−" } else { "" };
        hidden(&format!("{sign}{}", inr(amount)))
    };
    let verdict = show::verdict(returns.verdict.verdict);
    let detail = format!(
        "Verdict: {verdict}. {} {} of profit after charges, against {}, up to {}.",
        told(&returns.verdict.why),
        profit(returns.profit),
        profit(index.profit),
        long(returns.as_of)
    );
    (title, detail)
}

/// The arrow goes away with the amount: next to the price it tells whether the cost was higher.
fn change(amount: Option<Decimal>, currency: Option<Currency>, missing: &str) -> String {
    amount.zip(currency).map_or_else(
        || missing.to_string(),
        |(amount, currency)| {
            let text = signed(amount, &esc(&money(amount.abs(), currency)));
            format!("<span class=\"m\"><i>{text}</i></span>")
        },
    )
}

/// `raw` with every number hidden except days and percents, because a reason can name numbers of shares.
fn without_numbers(raw: &str) -> String {
    let mut out = String::new();
    let mut rest = raw;
    while let Some(at) = rest.find(|c: char| c.is_ascii_digit()) {
        let (before, from) = rest.split_at(at);
        let sign = before
            .strip_suffix('-')
            .or_else(|| before.strip_suffix('−'))
            .filter(|head| !head.ends_with(|c: char| c.is_alphanumeric()))
            .map(|head| &before[head.len()..]);
        let before = match sign {
            Some(sign) => &before[..before.len() - sign.len()],
            None => before,
        };
        let in_name = before.ends_with(|c: char| c.is_alphanumeric());
        out += &esc(before);
        let part_of_number = |c: char| c.is_ascii_digit() || matches!(c, '.' | ',' | '-' | ':');
        let end = from.find(|c| !part_of_number(c)).unwrap_or(from.len());
        let number = from[..end].trim_end_matches(['.', ',', '-', ':']);
        rest = &from[number.len()..];
        let stays = in_name || rest.starts_with('%') || number.parse::<NaiveDate>().is_ok();
        let full = sign.map_or_else(|| number.to_string(), |s| format!("{s}{number}"));
        out += &if stays { esc(&full) } else { hidden(&full) };
    }
    out + &esc(rest)
}

pub(super) fn day(share: &Share) -> String {
    share.day_pct.map_or_else(
        || DASH.into(),
        |pct| signed(pct.round_dp(2), &format!("{:.2}%", pct.abs())),
    )
}

/// The way to another order, group or line: only the content changes.
fn stay(asked: Listed, class: &str, here: bool, text: &str) -> String {
    format!(
        "<a class=\"stay {class}\" href=\"{}\"{}>{text}</a>",
        esc(&asked.address()),
        if here { " aria-current=\"true\"" } else { "" }
    )
}

fn table(view: &View, asked: Listed, earned: &Earned, report: Option<&Report>) -> String {
    let mut out = String::from("<div class=\"bar\">");
    if !view.groups.is_empty() {
        out += "<span class=\"pick\" role=\"group\" aria-label=\"Group\">";
        out += &stay(Listed { group: 0, ..asked }, "", asked.group == 0, "All");
        for (n, (name, _)) in view.groups.iter().enumerate() {
            let group = n + 1;
            out += &stay(
                Listed { group, ..asked },
                "",
                asked.group == group,
                &esc(name),
            );
        }
        out += "</span>";
    }
    // Filtering needs the script, which takes `hidden` away.
    out += "<label class=\"filter\" hidden>Find <input type=\"search\" placeholder=\"symbol\"></label></div>";

    let lines = lines(view, asked, report);
    // While amounts are hidden the script asks for this order instead, and the rows wait for it.
    let instead = if asked.by.is_amount() {
        let part = Listed {
            by: By::Part,
            down: true,
            ..asked
        };
        format!(" data-by-amount=\"{}\"", esc(&part.address()))
    } else {
        String::new()
    };
    let _ = write!(
        out,
        "<div class=\"scroll\"><table class=\"shares\"{instead}><thead><tr>"
    );
    for (by, _, head) in By::EACH {
        let here = by == asked.by;
        // A column begins with the largest, and names with A.
        let down = if here { !asked.down } else { by != By::Name };
        let (order, mark) = match (here, asked.down) {
            (true, true) => (" aria-sort=\"descending\"", " ▾"),
            (true, false) => (" aria-sort=\"ascending\"", " ▴"),
            _ => ("", ""),
        };
        let way = stay(
            Listed { by, down, ..asked },
            "",
            false,
            &format!("{head}{mark}"),
        );
        let way = if by.is_amount() {
            format!("<span class=\"paid\">{way}</span><span class=\"unpaid\">{head}</span>")
        } else {
            way
        };
        let _ = write!(out, "<th{order}>{way}</th>");
        if by == By::Part {
            out += "<th>Value</th>";
        }
    }
    out += "</tr></thead><tbody>";
    let not_measured = match earned {
        Earned::Later(Later::Asking) => SOON,
        _ => "not measured",
    };
    for line in &lines {
        out += &row(line, asked.line, not_measured);
    }
    let part: Decimal = lines.iter().filter_map(|l| l.own.part).sum();
    let sums: Vec<String> = worth(&lines)
        .iter()
        .map(|(currency, sum)| hidden(&money(*sum, *currency)))
        .collect();
    let _ = write!(
        out,
        "</tbody><tfoot><tr><td>{} together</td><td>{}</td><td colspan=\"7\" class=\"sums\">{}</td></tr></tfoot></table></div>\
         <p class=\"none\" hidden>No holding fits.</p>",
        lines.len(),
        share_text(part, 1),
        sums.join(" and ")
    );
    out
}

fn row(line: &Line<'_>, limit: u32, not_measured: &str) -> String {
    let (share, own) = (line.share, line.own);
    let over = own.part.is_some_and(|part| part > Decimal::from(limit));
    let over = if over {
        format!(" <span class=\"over\">▲ over {limit}%</span>")
    } else {
        String::new()
    };
    let value = own.value.zip(share.currency);
    let inr = Some(Currency::INR);
    format!(
        "<tr><td><a href=\"share?n={}\">{}</a></td><td>{}{over}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
        share.number,
        esc(&share.symbol),
        own.part.map_or_else(|| DASH.into(), |p| share_text(p, 1)),
        value.map_or_else(|| DASH.into(), |(v, c)| hidden(&money(v, c))),
        day(share),
        share
            .last
            .map_or_else(|| DASH.into(), |p| esc(&shown(p, share.currency))),
        own.cost
            .map_or_else(|| DASH.into(), |c| hidden(&shown(c, share.currency))),
        change(own.gain, share.currency, DASH),
        change(line.earned, inr, not_measured),
        change(line.index, inr, not_measured),
    )
}

/// Where the numbers are from, and what is missing.
fn about(earned: &Earned, report: Option<&Report>) -> String {
    let mut out = String::from(
        "<p class=\"small\">Value and cost are those of <code>stockwise watch --portfolio</code>, without charges and dividends. ",
    );
    out += match earned {
        Earned::NoTrades => {
            "What your shares earned after charges needs <a href=\"#trades\">your dated trades</a>.</p>"
        }
        Earned::Later(Later::Asking) => "What they earned after charges is being worked out.</p>",
        Earned::Later(Later::Failed(_)) => "What they earned after charges is not known now.</p>",
        Earned::Later(Later::Known(_)) | Earned::Older(..) => {
            "The last two columns are profit after charges, for shares in India, as in <code>stockwise holdings returns</code>.</p>"
        }
    };
    if matches!(earned, Earned::NoTrades) {
        out += "<div id=\"trades\"><pre>stockwise holdings trades orders.xlsx --broker groww</pre><button type=\"button\" class=\"copy\">Copy</button></div>";
    }
    if let Earned::Later(Later::Failed(why)) = earned {
        let _ = write!(out, "<p class=\"small\">{}.</p>", told(why));
    }
    if let Earned::Older(_, why) = earned {
        let _ = write!(
            out,
            "<p class=\"small\">These are from before. They could not be worked out again: {}.</p>",
            told(why)
        );
    }
    let Some(report) = report else { return out };
    let left = &report.returns.left_out;
    if !left.is_empty() {
        let _ = write!(
            out,
            "<details class=\"more\" data-id=\"left\"><summary>{} not in what they earned</summary><ul>",
            left.len()
        );
        for one in left {
            let _ = write!(
                out,
                "<li>{}: {}</li>",
                esc(&one.share),
                without_numbers(&one.why)
            );
        }
        out += "</ul></details>";
    }
    let unsure = show::unsure(report);
    if !unsure.is_empty() {
        out +=
            "<details class=\"more\" data-id=\"unsure\"><summary>What is not certain</summary><ul>";
        for note in unsure {
            let _ = write!(out, "<li>{}</li>", told(&note));
        }
        out += "</ul></details>";
    }
    out
}

/// Bars shown before "and 3 smaller ones".
const BARS: usize = 15;

fn weights_html(view: &View, asked: Listed) -> String {
    let line = asked.line;
    let found = weights(view, line);
    let Some((_, _, largest, _)) = found.shares.first() else {
        return String::new();
    };
    let over: Vec<&str> = found
        .shares
        .iter()
        .filter(|s| s.2 > Decimal::from(line))
        .map(|s| s.0.as_str())
        .collect();
    let said = match over.as_slice() {
        [] => format!("Nothing is over the {line}% line."),
        [one] => format!("{one} is over the {line}% line."),
        several => format!("{} are over the {line}% line.", several.join(", ")),
    };
    let possible = found.shares.iter().any(|s| s.3.is_some());
    let moved = view.total.and_then(|(currency, total)| {
        let moved = total.checked_mul(found.over)? / Decimal::ONE_HUNDRED;
        Some(money(moved, currency))
    });
    let moved = match (over.is_empty(), possible, moved) {
        (false, true, Some(moved)) => format!(" To keep to it, {moved} would be in other shares."),
        (false, false, _) => " With so few shares this line cannot be kept.".into(),
        _ => String::new(),
    };
    let mut out = format!(
        "<section class=\"wrap piece\"><h2>How much is in each share?</h2><p><strong>{}</strong>{}</p>\
         <p class=\"bar\"><label class=\"slide\" hidden>My line <input type=\"range\" min=\"{}\" max=\"{}\" value=\"{line}\" data-address=\"{}\"> <output>{line}%</output></label>\
         <span class=\"pick\" role=\"group\" aria-label=\"My line\">",
        esc(&said),
        told(&moved),
        LINES.start(),
        LINES.end(),
        esc(&Listed { line: 0, ..asked }.address()),
    );
    for each in [10, 20, 25, 30, 40] {
        out += &stay(
            Listed {
                line: each,
                ..asked
            },
            "",
            each == line,
            &format!("{each}%"),
        );
    }
    out += "</span></p><div class=\"weights\">";
    let top = largest.to_f64().unwrap_or(0.0).max(f64::from(line)) * 1.05;
    let x = |part: f64| part / top * 1000.0;
    for (symbol, number, part, then) in found.shares.iter().take(BARS) {
        let now = x(part.to_f64().unwrap_or(0.0));
        let (tall, then) = match then {
            Some(then) => (
                11,
                format!(
                    "<rect class=\"then\" y=\"13\" width=\"{:.1}\" height=\"6\"/>",
                    x(*then)
                ),
            ),
            None => (16, String::new()),
        };
        let _ = write!(
            out,
            "<div><a href=\"share?n={number}\">{}</a><svg viewBox=\"0 0 1000 20\" preserveAspectRatio=\"none\" aria-hidden=\"true\">\
             <rect class=\"now\" width=\"{now:.1}\" height=\"{tall}\"/>{then}<path class=\"limit\" d=\"M{:.1} -4V24\"/></svg><span>{}</span></div>",
            esc(symbol),
            x(f64::from(line)),
            share_text(*part, 1)
        );
    }
    out += "</div>";
    if let Some(more) = found.shares.len().checked_sub(BARS).filter(|n| *n > 0) {
        let _ = write!(
            out,
            "<p class=\"small\">and {more} smaller ones in the list above</p>"
        );
    }
    out += "<p class=\"small\">Blue: now.";
    if possible {
        out += " Grey: if nothing could be over the line and the others grew in proportion.";
    }
    out + " Only arithmetic: it counts no charges and no tax, and it does not say that you should. The line is not saved.</p></section>"
}

/// The value next to the same money in the index, and how far each was below its best day.
fn curves(report: &Report) -> String {
    let days = report.daily.as_ref().map_or(&[][..], |d| &d.days);
    if days.len() < 2 {
        return String::new();
    }
    let step = step_for(days.len());
    let note = match step {
        Step::Day => "",
        Step::Week => "<p class=\"small\">One point for each week, its last day.</p>",
        Step::Month => "<p class=\"small\">One point for each month, its last day.</p>",
    };
    format!(
        "<section class=\"wrap piece two\"><div><h2>Your shares in India and the same money in the index</h2>\
         <div class=\"paid\">{}{note}</div><p class=\"unpaid\">Hidden with your amounts, because its steps show when you put in how much.</p></div>\
         <div><h2>How far below the best day?</h2>{}{note}</div></section>",
        value_chart(days, step),
        fall_chart(days, step)
    )
}

fn value_chart(days: &[DayValue], step: Step) -> String {
    let days = thin(days, step, |d| d.day);
    let own = || days.iter().filter_map(|d| Some((d.day, d.value.to_f64()?)));
    let index = || {
        days.iter()
            .filter_map(|d| Some((d.day, d.index?.to_f64()?)))
    };
    let zero = days.first().map(|d| (d.day, 0.0));
    let Some(scale) = Scale::new(own().chain(index()).chain(zero)) else {
        return String::new();
    };
    let inr = |amount: Decimal| {
        let sign = if amount.is_sign_negative() { "−" } else { "" };
        hidden(&format!("{sign}{}", money(amount.abs(), Currency::INR)))
    };
    let level = |level: f64| {
        let amount = Decimal::from_f64_retain(level).unwrap_or_default().round();
        let sign = if amount.is_sign_negative() && !amount.is_zero() {
            "−"
        } else {
            ""
        };
        format!("{sign}{}", esc(&money(amount.abs(), Currency::INR)))
    };
    let on: Vec<NaiveDate> = days.iter().map(|d| d.day).collect();
    let mut out = frame(
        "Value of your shares in India and of the same money in the index fund",
        &scale,
        level,
        &on,
        &[Drawn::new("s1", index()), Drawn::new("s0", own())],
        "",
    );
    out += "<p class=\"keys\">";
    out += &key("s0", "Your shares");
    out += &key("s1", "Same money in the index");
    out += "</p>";
    let rows: Vec<(NaiveDate, Vec<String>)> = days
        .iter()
        .map(|d| {
            (
                d.day,
                vec![inr(d.value), d.index.map_or_else(|| DASH.into(), inr)],
            )
        })
        .collect();
    out + &as_table(
        "value",
        &["Your shares", "Same money in the index"],
        &rows,
        &scale,
    )
}

/// How far `growth` is below its highest point so far, in percent.
fn falls(growth: impl Iterator<Item = (NaiveDate, f64)>) -> Vec<(NaiveDate, f64)> {
    let mut best = 0.0_f64;
    growth
        .map(|(day, value)| {
            best = best.max(value);
            (
                day,
                if best > 0.0 {
                    (value / best - 1.0) * 100.0
                } else {
                    0.0
                },
            )
        })
        .collect()
}

fn fall_chart(days: &[DayValue], step: Step) -> String {
    let own = falls(days.iter().map(|d| (d.day, d.growth)));
    let index = falls(days.iter().filter_map(|d| Some((d.day, d.index_growth?))));
    // The deepest day is looked for before days are left out of the drawing.
    let deepest = |falls: &[(NaiveDate, f64)]| {
        let deepest = falls.iter().min_by(|a, b| a.1.total_cmp(&b.1));
        let deepest = deepest.filter(|(_, fall)| *fall <= -0.05);
        deepest.map(|(day, fall)| format!("{} on {}", percent(*fall), long(*day)))
    };
    let (own_deepest, index_deepest) = (deepest(&own), deepest(&index));
    let (own, index) = (thin(&own, step, |p| p.0), thin(&index, step, |p| p.0));
    let Some(scale) = Scale::new(own.iter().chain(&index).copied()) else {
        return String::new();
    };
    let on: Vec<NaiveDate> = own.iter().map(|p| p.0).collect();
    let mut out = frame(
        "How far your shares in India and the index were below their best day",
        &scale,
        percent,
        &on,
        &[
            Drawn::new("s1", index.iter().copied()),
            Drawn::new("s0", own.iter().copied()),
        ],
        "",
    );
    out += "<p class=\"keys\">";
    out += &key("s0", "Your shares");
    if !index.is_empty() {
        out += &key("s1", "Index");
    }
    out += "</p><p class=\"small\">";
    if let Some(deepest) = own_deepest {
        let _ = write!(out, "Deepest: {deepest}.");
    }
    if let Some(deepest) = index_deepest {
        let _ = write!(out, " The index: {deepest}.");
    }
    out += " Money that you put in or took out is no gain and no fall.</p>";
    let rows: Vec<(NaiveDate, Vec<String>)> = own
        .iter()
        .map(|(day, fall)| {
            let index = index.iter().find(|p| p.0 == *day);
            let index = index.map_or_else(|| DASH.into(), |p| percent(p.1));
            (*day, vec![percent(*fall), index])
        })
        .collect();
    out + &as_table("fall", &["Your shares", "Index"], &rows, &scale)
}

fn percent(value: f64) -> String {
    let text = format!("{:.1}%", value.abs());
    let text = text.replace(".0%", "%");
    if value < 0.0 && text != "0%" {
        format!("−{text}")
    } else {
        text
    }
}

fn paper_only(view: &View) -> String {
    let paper: Vec<&Share> = view.shares.iter().filter(|s| s.held.is_none()).collect();
    if paper.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "<section class=\"wrap piece\"><h2>Only in your paper account <em>Paper money</em></h2><ul class=\"links\">",
    );
    for share in paper {
        let _ = write!(
            out,
            "<li><a href=\"share?n={}\">{}</a></li>",
            share.number,
            esc(&share.symbol)
        );
    }
    out + "</ul></section>"
}
