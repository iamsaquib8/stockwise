//! The page of one share, as finished HTML.

use super::chart::{BOTTOM, Line, Scale, as_table, frame, key};
use super::facts::{Share, View};
use super::page::{esc, hidden, markets, signed, told};
use super::share::{Asked, Chart, Mark, Period, Point, Step, Story, What, date, own_words, shown};
use chrono::NaiveDate;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use stockwise_engine::extension_text;
use stockwise_engine::insights::{money, share_text};
use stockwise_types::{Side, fmt_age};

/// From here on dividends and splits are not drawn in a narrow window.
const MANY_EVENTS: usize = 12;
pub(super) const DASH: &str = "not known";

/// What a refresh of the page of a share replaces.
pub(super) fn share(view: &View, story: &Story) -> String {
    let share = &story.share;
    let symbol = esc(&share.symbol);
    let mut out = markets(view);
    out += "<div class=\"lead\"><p class=\"back\"><a href=\"holdings\">Holdings</a>";
    if let Some((number, next)) = &story.next {
        let _ = write!(out, "<a href=\"share?n={number}\">Next: {}</a>", esc(next));
    }
    let headline = share.movement.clone().unwrap_or_else(|| match share.last {
        Some(_) => format!("{}: no previous close to compare with.", share.symbol),
        None => format!("{} has no price yet.", share.symbol),
    });
    let _ = write!(out, "</p><h1>{}</h1><p>", esc(&headline));
    if let Some(last) = share.last {
        let age = share.age_secs.unwrap_or(0).saturating_mul(1_000_000_000);
        let _ = write!(
            out,
            "The price is {}, {} old.",
            esc(&shown(last, share.currency)),
            esc(&fmt_age(age))
        );
    }
    out += match share.held {
        Some(_) => "",
        None => " You do not hold it; your paper account does.",
    };
    out += "</p></div></div></div><section class=\"wrap piece\" id=\"chart\">";
    out += &periods(story);
    match &story.chart {
        Some(chart) => out += &chart_html(chart, share),
        None if story.waiting => out += "<p>Getting older prices.</p>",
        None => out += "<p>There are no prices for this period.</p>",
    }
    if story.waiting && story.chart.is_some() {
        out += "<p class=\"small\">These are the prices saved on this computer. Newer ones and your trades follow.</p>";
    }
    for why in &story.missing {
        let _ = write!(out, "<p class=\"small\">{}.</p>", told(why));
    }
    if story.waiting {
        out += "<span data-waiting hidden></span>";
    }
    out += "</section><section class=\"wrap piece two\">";
    out += &own(share);
    out += &rules(story);
    out += "</section><section class=\"wrap piece two\">";
    out += &trades(story, &symbol);
    out += &notes(story);
    out + "</section>"
}

/// For a share that was there when its page was opened.
pub(super) fn gone(view: &View) -> String {
    markets(view)
        + "<div class=\"lead\"><p class=\"back\"><a href=\"holdings\">Holdings</a></p><h1>This share is no longer \
           in your holdings or your paper account.</h1></div></div></div>"
}

fn periods(story: &Story) -> String {
    let mut out =
        String::from("<p class=\"bar\"><span class=\"pick\" role=\"group\" aria-label=\"Period\">");
    for period in Period::EACH {
        let (short, long) = period.words();
        let here = if period == story.asked.period {
            " aria-current=\"true\""
        } else {
            ""
        };
        let asked = Asked {
            period,
            ..story.asked
        };
        let _ = write!(
            out,
            "<a class=\"stay\" href=\"{}\" aria-label=\"{long}\"{here}>{short}</a>",
            esc(&asked.address())
        );
    }
    out += "</span>";
    if let Some(pct) = story.chart.as_ref().and_then(|c| c.change_pct) {
        let _ = write!(
            out,
            "<span>{} in this period</span>",
            signed(pct.round_dp(1), &format!("{:.1}%", pct.abs()))
        );
    }
    out + "</p>"
}

/// What the user has of the share.
fn own(share: &Share) -> String {
    let Some(own) = &share.held else {
        return "<div><h2>What you have</h2><p>Nothing in your real holdings. Paper money is never added to them.</p></div>".into();
    };
    let amount = |amount: Option<Decimal>| match (amount, share.currency) {
        (Some(amount), Some(currency)) => hidden(&money(amount, currency)),
        _ => DASH.into(),
    };
    let gain = own.gain.zip(share.currency).map_or_else(
        || DASH.to_string(),
        |(gain, currency)| signed(gain, &hidden(&money(gain.abs(), currency))),
    );
    format!(
        "<div><h2>What you have</h2><dl class=\"facts\"><dt>Shares</dt><dd>{}</dd><dt>Worth</dt><dd>{}</dd>\
         <dt>Part of your holdings</dt><dd>{}</dd><dt>Average cost</dt><dd>{}</dd><dt>Against cost</dt><dd>{gain}</dd></dl>\
         <p class=\"small\">Without charges and dividends. <code>stockwise holdings returns</code> counts them.</p></div>",
        hidden(&own.qty.normalize().to_string()),
        amount(own.value),
        own.part.map_or_else(|| DASH.into(), |p| share_text(p, 1)),
        own.cost
            .map_or_else(|| DASH.into(), |c| hidden(&shown(c, share.currency))),
    )
}

fn rules(story: &Story) -> String {
    let mut out = String::from("<div><h2>What your rules said</h2>");
    if story.rules.is_empty() {
        let _ = write!(
            out,
            "<p>No signal is saved for this share. This makes the first one:</p><div><pre>stockwise signal check sma-cross --symbols {}</pre><button type=\"button\" class=\"copy\">Copy</button></div></div>",
            esc(&stockwise_engine::shell_quote(&story.share.symbol))
        );
        return out;
    }
    out += "<table class=\"words\"><thead><tr><th>Rule</th><th>Answer</th><th>Checked on</th></tr></thead><tbody>";
    for (n, said) in story.rules.iter().enumerate() {
        let here = story.asked.rule == Some(n);
        let asked = Asked {
            rule: Some(n),
            ..story.asked
        };
        let mark = match said.answer.word() {
            "ENTER" => "▲",
            "EXIT" => "▼",
            "HOLD" => "●",
            _ => "○",
        };
        let since = said
            .since
            .map_or_else(String::new, |d| format!("<small>since {}</small>", long(d)));
        let run = said.extension.map_or_else(String::new, |atrs| {
            format!("<small>extension: {}</small>", extension_text(atrs))
        });
        let _ = write!(
            out,
            "<tr><td><a class=\"stay\" href=\"{}\"{}>{}</a></td><td><span class=\"say\">{mark} {}</span>{since}{run}</td><td>{}</td></tr>",
            esc(&asked.address()),
            if here { " aria-current=\"true\"" } else { "" },
            esc(&said.title),
            said.answer.word(),
            long(said.day)
        );
    }
    out + "</tbody></table><p class=\"small\">Output of rules you chose, not advice. HOLD is not a signal to buy now. \
           The chart marks the ENTER and EXIT of the rule in bold; open another to see its own.</p></div>"
}

fn trades(story: &Story, symbol: &str) -> String {
    let mut out = String::from("<div><h2>Your trades</h2>");
    if story.trades.is_empty() {
        let _ = write!(
            out,
            "<p>No dated trades of {symbol} are imported.</p><div><pre>stockwise holdings trades orders.xlsx --broker groww</pre><button type=\"button\" class=\"copy\">Copy</button></div></div>"
        );
        return out;
    }
    out += "<div class=\"scroll\"><table><thead><tr><th>Day</th><th>Side</th><th>Shares</th><th>Price</th></tr></thead><tbody>";
    for trade in &story.trades {
        let _ = write!(
            out,
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            long(date(trade.day)),
            match trade.side {
                Side::Buy => "buy",
                Side::Sell => "sell",
            },
            hidden(&trade.qty.normalize().to_string()),
            hidden(&shown(trade.price, story.share.currency))
        );
    }
    out + "</tbody></table></div><p class=\"small\">As they were made, before any later split.</p></div>"
}

fn notes(story: &Story) -> String {
    let mut out = String::from("<div><h2>Your notes <em>Paper money</em></h2>");
    if story.notes.is_empty() {
        return out + "<p>No note on a paper order of this share.</p></div>";
    }
    out += "<dl class=\"facts\">";
    for note in &story.notes {
        let _ = write!(
            out,
            "<dt>{}</dt><dd>{}</dd>",
            long(note.day),
            told(&note.text)
        );
    }
    out + "</dl></div>"
}

/// `1 Mar 2026`.
pub(super) fn long(day: NaiveDate) -> String {
    day.format("%-d %b %Y").to_string()
}

fn chart_html(chart: &Chart, share: &Share) -> String {
    let closes = || {
        chart
            .points
            .iter()
            .filter_map(|p| Some((p.day, p.close.to_f64()?)))
    };
    let averages = || {
        chart
            .points
            .iter()
            .filter_map(|p| Some((p.day, p.average?)))
    };
    // From what everybody knows. What the user paid must not move the axis, where it could be read.
    let Some(scale) = Scale::new(closes().chain(averages())) else {
        return "<p>These prices cannot be drawn.</p>".into();
    };
    let cost = share.held.as_ref().and_then(|own| own.cost);
    let near = cost
        .and_then(|c| c.to_f64())
        .filter(|c| (scale.low..=scale.high).contains(c));
    let mut over = String::new();
    if let Some(near) = near {
        let y = scale.y(near);
        let _ = write!(
            over,
            "<g class=\"paid\"><line class=\"cost\" x1=\"0\" x2=\"100%\" y1=\"{y:.1}\" y2=\"{y:.1}\"/><text class=\"name\" x=\"1%\" y=\"{:.1}\">Your average cost</text></g>",
            y - 6.0
        );
    }
    // Ten years of dividends do not fit a narrow window. They are in the table.
    let event = |m: &&Mark| matches!(m.what, What::Dividend | What::Split);
    let crowded = chart.marks.iter().filter(event).count() > MANY_EVENTS;
    // The user's own trades are drawn last, over the others.
    let own = |m: &&Mark| matches!(m.what, What::Buy | What::Sell);
    let others = chart.marks.iter().filter(|m| !own(m));
    for mark in others.chain(chart.marks.iter().filter(own)) {
        over += &mark_html(mark, &scale, line_at(&chart.points, mark.day), crowded);
    }
    let days: Vec<NaiveDate> = chart.points.iter().map(|p| p.day).collect();
    let mut out = frame(
        &format!("Chart of the closing price of {}", share.symbol),
        &scale,
        |level| level_text(level, share),
        &days,
        &[Line::new("s2", averages()), Line::new("s0", closes())],
        &over,
    );
    out += "<p class=\"keys\">";
    out += &key("s0", "Close");
    if chart.points.iter().any(|p| p.average.is_some()) {
        out += &key("s2", "200-day average");
    }
    for (what, sign, name) in [
        (
            [What::Buy, What::Sell],
            ["buy", "sell"],
            "Your buys and sales",
        ),
        (
            [What::Enter, What::Exit],
            ["enter", "exit"],
            "ENTER and EXIT of your rule",
        ),
        (
            [What::Dividend, What::Split],
            ["event", "event"],
            "D dividend, S split",
        ),
    ] {
        if chart.marks.iter().any(|m| what.contains(&m.what)) {
            let _ = write!(
                out,
                "<span>{}{}{name}</span>",
                sign_html(what[0], sign[0]),
                sign_html(what[1], sign[1])
            );
        }
    }
    out += "</p>";
    if let Some(cost) = cost.filter(|_| near.is_none()) {
        let _ = write!(
            out,
            "<p class=\"small paid\">Your average cost, {}, is outside this chart.</p>",
            hidden(&shown(cost, share.currency))
        );
    }
    out += match chart.step {
        Step::Day => "",
        Step::Week => "<p class=\"small\">One point for each week, its last close.</p>",
        Step::Month => "<p class=\"small\">One point for each month, its last close.</p>",
    };
    if chart.open_day {
        out += "<p class=\"small\">The last point is the newest price, not a close.</p>";
    }
    out + &table(chart, share, &scale)
}

/// `₹1,250`, without decimals that say nothing.
fn level_text(level: f64, share: &Share) -> String {
    let level = Decimal::from_f64_retain(level)
        .unwrap_or_default()
        .round_dp(6);
    let text = shown(level.abs(), share.currency);
    let text = text.strip_suffix(".00").unwrap_or(&text);
    let sign = if level.is_sign_negative() && !level.is_zero() {
        "−"
    } else {
        ""
    };
    format!("{sign}{}", esc(text))
}

fn shape(what: What) -> &'static str {
    match what {
        What::Buy => "M0 -1l8 15h-16z",
        What::Sell => "M0 1l8 -15h-16z",
        What::Enter => "M0 0l5 9h-10z",
        What::Exit => "M0 0l5 -9h-10z",
        What::Dividend | What::Split => "",
    }
}

fn sign_html(what: What, class: &str) -> String {
    match what {
        What::Dividend | What::Split => String::new(),
        _ => {
            let up = matches!(what, What::Buy | What::Enter);
            format!(
                "<svg class=\"sign\" viewBox=\"-9 {} 18 16\" aria-hidden=\"true\"><path class=\"mark {class}\" d=\"{}\"/></svg>",
                if up { "-1.5" } else { "-14.5" },
                shape(what)
            )
        }
    }
}

/// Where the line of closes is on `day`.
fn line_at(points: &[Point], day: NaiveDate) -> Option<f64> {
    let after = points.partition_point(|p| p.day < day);
    let next = points.get(after).or(points.last())?;
    let close = next.close.to_f64()?;
    let Some(before) = after.checked_sub(1).and_then(|i| points.get(i)) else {
        return Some(close);
    };
    let span = (next.day - before.day).num_days().max(1).to_f64()?;
    let part = (day - before.day).num_days().to_f64()? / span;
    let from = before.close.to_f64()?;
    Some(from + (close - from) * part.min(1.0))
}

/// `close` is where the line is on that day.
fn mark_html(mark: &Mark, scale: &Scale, close: Option<f64>, crowded: bool) -> String {
    let x = scale.x(mark.day);
    let (letter, class) = match mark.what {
        What::Dividend => ("D", "event"),
        What::Split => ("S", "event"),
        What::Buy => ("", "buy"),
        What::Sell => ("", "sell"),
        What::Enter => ("", "enter"),
        What::Exit => ("", "exit"),
    };
    if !letter.is_empty() {
        let y = BOTTOM - 10.0;
        let wide = if crowded { " wide" } else { "" };
        return format!(
            "<circle class=\"mark event{wide}\" cx=\"{x:.2}%\" cy=\"{y}\" r=\"7.5\"/><text class=\"letter{wide}\" x=\"{x:.2}%\" y=\"{}\">{letter}</text>",
            y + 3.8
        );
    }
    // Buys stand under the price and point up to it, sales above it.
    let gap = if matches!(mark.what, What::Buy | What::Enter) {
        6.0
    } else {
        -6.0
    };
    let at = |price: f64| {
        format!(
            "<svg x=\"{x:.2}%\" y=\"{:.1}\"><path class=\"mark {class}\" d=\"{}\"/></svg>",
            scale.y(price.clamp(scale.low, scale.high)) + gap,
            shape(mark.what)
        )
    };
    let on_line = close.map(at).unwrap_or_default();
    match mark.price.and_then(|p| p.to_f64()) {
        // Beside the axis its height says what was paid, so there is another one for when amounts are hidden.
        Some(paid) => format!(
            "<g class=\"paid\">{}</g><g class=\"unpaid\">{on_line}</g>",
            at(paid)
        ),
        None => on_line,
    }
}

/// The same numbers as a table, with what happened on each day.
fn table(chart: &Chart, share: &Share, scale: &Scale) -> String {
    let mut on: BTreeMap<usize, Vec<&Mark>> = BTreeMap::new();
    for mark in &chart.marks {
        // In a chart of weeks or months, a mark belongs to the next point.
        let at = chart.points.partition_point(|p| p.day < mark.day);
        on.entry(at.min(chart.points.len() - 1))
            .or_default()
            .push(mark);
    }
    let rows = chart.points.iter().enumerate().map(|(i, point)| {
        let what = on.get(&i).into_iter().flatten().map(|mark| {
            // A share pays everybody the same dividend: only trades are the user's own.
            let text = match mark.what {
                What::Buy | What::Sell => match (mark.qty, mark.price) {
                    (Some(qty), Some(price)) => {
                        let (done, shares) = own_words(mark.what, qty);
                        format!(
                            "You {done} {} {shares} at {}",
                            hidden(&qty.normalize().to_string()),
                            hidden(&shown(price, share.currency))
                        )
                    }
                    _ => told(&mark.text),
                },
                _ => esc(&mark.text),
            };
            if mark.day == point.day {
                text
            } else {
                format!("{}: {text}", long(mark.day))
            }
        });
        let what: Vec<String> = what.collect();
        let average = point.average.and_then(Decimal::from_f64_retain);
        let cells = vec![
            esc(&shown(point.close, share.currency)),
            average.map_or_else(String::new, |a| esc(&shown(a, share.currency))),
            what.join("; "),
        ];
        (point.day, cells)
    });
    let rows: Vec<(NaiveDate, Vec<String>)> = rows.collect();
    as_table("closes", &["Close", "200-day average", ""], &rows, scale)
}
