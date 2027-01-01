//! The list of holdings and the page of one share, as finished HTML.

use super::facts::{Own, Share, View};
use super::page::{esc, hidden, markets, signed, told};
use super::share::{Asked, Chart, Mark, Period, Point, Step, Story, What, date, own_words, shown};
use chrono::{Datelike, NaiveDate};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use stockwise_engine::insights::{money, share_text};
use stockwise_types::{Side, fmt_age};

const DASH: &str = "not known";

/// What a refresh of the list replaces.
pub(super) fn holdings(view: &View) -> String {
    let held: Vec<(&Share, &Own)> = view
        .shares
        .iter()
        .filter_map(|s| Some((s, s.held.as_ref()?)))
        .collect();
    let paper: Vec<&Share> = view.shares.iter().filter(|s| s.held.is_none()).collect();
    let title = match held.len() {
        0 => "No holdings yet.".to_string(),
        1 => "You hold 1 share.".into(),
        n => format!("You hold {n} different shares."),
    };
    let mut out = markets(view);
    let _ = write!(
        out,
        "<div class=\"lead\"><h1>{title}</h1><p>Open one to see its price over time, with your own trades on it.</p></div></div></div>"
    );
    out += "<section class=\"wrap piece\">";
    if held.is_empty() {
        out += "<p>Import your broker's file, or add <code>[[lots]]</code> to stockwise.toml.</p><div><pre>stockwise holdings import holdings.xlsx --broker groww</pre><button type=\"button\" class=\"copy\">Copy</button></div>";
    } else {
        out += "<div class=\"scroll\"><table class=\"shares\"><thead><tr><th>Share</th><th>Part</th><th>Value</th><th>Latest day</th><th>Price</th><th>Average cost</th><th>Against cost</th></tr></thead><tbody>";
        for (share, own) in &held {
            let amount = |amount: Option<Decimal>| match (amount, share.currency) {
                (Some(amount), Some(currency)) => hidden(&money(amount, currency)),
                _ => DASH.into(),
            };
            let gain = own.gain.zip(share.currency).map_or_else(
                || DASH.to_string(),
                |(gain, currency)| signed(gain, &hidden(&money(gain.abs(), currency))),
            );
            let _ = write!(
                out,
                "<tr><td><a href=\"share?n={}\">{}</a></td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{gain}</td></tr>",
                share.number,
                esc(&share.symbol),
                own.part.map_or_else(String::new, |p| share_text(p, 1)),
                amount(own.value),
                day(share),
                share
                    .last
                    .map_or_else(|| DASH.into(), |p| esc(&shown(p, share.currency))),
                own.cost
                    .map_or_else(|| DASH.into(), |c| hidden(&shown(c, share.currency))),
            );
        }
        out += "</tbody></table></div><p class=\"small\">The same numbers as in <code>stockwise watch --portfolio</code>. Against cost counts no charges and no dividends; <code>stockwise holdings returns</code> does.</p>";
    }
    out += "</section>";
    if !paper.is_empty() {
        out += "<section class=\"wrap piece\"><h2>Only in your paper account <em>Paper money</em></h2><ul class=\"links\">";
        for share in paper {
            let _ = write!(
                out,
                "<li><a href=\"share?n={}\">{}</a></li>",
                share.number,
                esc(&share.symbol)
            );
        }
        out += "</ul></section>";
    }
    out
}

fn day(share: &Share) -> String {
    share.day_pct.map_or_else(
        || DASH.into(),
        |pct| signed(pct.round_dp(2), &format!("{:.2}%", pct.abs())),
    )
}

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
        let _ = write!(
            out,
            "<tr><td><a class=\"stay\" href=\"{}\"{}>{}</a></td><td><span class=\"say\">{mark} {}</span>{since}</td><td>{}</td></tr>",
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
fn long(day: NaiveDate) -> String {
    day.format("%-d %b %Y").to_string()
}

const HEIGHT: f64 = 320.0;
const TOP: f64 = 22.0;
const BOTTOM: f64 = 290.0;
/// From here on dividends and splits are not drawn in a narrow window.
const MANY_EVENTS: usize = 12;

/// Where days and prices are on the drawing. Across it counts in percent, so that it fits every window.
struct Scale {
    from: NaiveDate,
    days: f64,
    low: f64,
    high: f64,
    step: f64,
}

impl Scale {
    /// From what everybody knows. What the user paid must not move the axis, where it could be read.
    fn new(points: &[Point]) -> Option<Self> {
        let (first, last) = (points.first()?, points.last()?);
        let closes = points.iter().filter_map(|p| p.close.to_f64());
        let (low, high) = closes
            .chain(points.iter().filter_map(|p| p.average))
            .filter(|v| v.is_finite())
            .fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), v| {
                (a.min(v), b.max(v))
            });
        let step = round_step((high - low).max(high.abs() * 0.01))?;
        let (mut low, mut high) = ((low / step).floor(), (high / step).ceil());
        // A price that never changes can lie on a line of the grid.
        if high - low < 1.0 {
            (low, high) = (low - 1.0, high + 1.0);
        }
        Some(Self {
            from: first.day,
            days: (last.day - first.day).num_days().max(1).to_f64()?,
            low: low * step,
            high: high * step,
            step,
        })
    }

    /// In percent of the width, a little away from both edges.
    fn x(&self, day: NaiveDate) -> f64 {
        let days = (day - self.from).num_days().to_f64().unwrap_or(0.0);
        1.0 + days / self.days * 98.0
    }

    fn y(&self, value: f64) -> f64 {
        BOTTOM - (value - self.low) / (self.high - self.low) * (BOTTOM - TOP)
    }
}

/// A round step that gives three to six lines.
fn round_step(span: f64) -> Option<f64> {
    let rough = span / 5.0;
    let unit = 10_f64.powf(rough.log10().floor());
    let step = [1.0, 2.0, 5.0, 10.0]
        .into_iter()
        .find(|m| rough <= m * unit)?
        * unit;
    (step.is_finite() && step > 0.0).then_some(step)
}

fn chart_html(chart: &Chart, share: &Share) -> String {
    let Some(scale) = Scale::new(&chart.points) else {
        return "<p>These prices cannot be drawn.</p>".into();
    };
    let cost = share.held.as_ref().and_then(|own| own.cost);
    let near = cost
        .and_then(|c| c.to_f64())
        .filter(|c| (scale.low..=scale.high).contains(c));
    let mut out = format!(
        "<div class=\"chart\" tabindex=\"0\" role=\"group\" aria-label=\"Chart of the closing price of {}. Left and right read it day by day; the table below has the same numbers.\">\
         <svg class=\"levels\" width=\"72\" height=\"{HEIGHT}\" aria-hidden=\"true\">",
        esc(&share.symbol)
    );
    let count = ((scale.high - scale.low) / scale.step)
        .round()
        .to_i32()
        .unwrap_or(0);
    let levels: Vec<f64> = (0..=count)
        .map(|i| scale.low + f64::from(i) * scale.step)
        .collect();
    for level in &levels {
        let _ = write!(
            out,
            "<text class=\"end\" x=\"64\" y=\"{:.1}\">{}</text>",
            scale.y(*level) + 4.0,
            level_text(*level, share)
        );
    }
    let _ = write!(
        out,
        "</svg><svg class=\"plot\" width=\"100%\" height=\"{HEIGHT}\" aria-hidden=\"true\">"
    );
    for level in &levels {
        let y = scale.y(*level);
        let _ = write!(
            out,
            "<line class=\"grid\" x1=\"0\" x2=\"100%\" y1=\"{y:.1}\" y2=\"{y:.1}\"/>"
        );
    }
    for (day, name, narrow) in day_names(chart) {
        let _ = write!(
            out,
            "<text class=\"mid{}\" x=\"{:.2}%\" y=\"{}\">{name}</text>",
            if narrow { "" } else { " wide" },
            scale.x(day),
            HEIGHT - 8.0
        );
    }
    let line = |class: &str, points: Vec<(NaiveDate, f64)>| {
        let points: Vec<String> = points
            .iter()
            .map(|(day, v)| format!("{:.1},{:.1}", scale.x(*day) * 10.0, scale.y(*v)))
            .collect();
        format!(
            "<polyline class=\"line {class}\" points=\"{}\"/>",
            points.join(" ")
        )
    };
    let _ = write!(
        out,
        "<svg viewBox=\"0 0 1000 {HEIGHT}\" preserveAspectRatio=\"none\" width=\"100%\" height=\"{HEIGHT}\">{}{}</svg>",
        line(
            "s2",
            chart
                .points
                .iter()
                .filter_map(|p| Some((p.day, p.average?)))
                .collect()
        ),
        line(
            "s0",
            chart
                .points
                .iter()
                .filter_map(|p| Some((p.day, p.close.to_f64()?)))
                .collect()
        ),
    );
    if let Some(near) = near {
        let y = scale.y(near);
        let _ = write!(
            out,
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
        out += &mark_html(mark, &scale, line_at(&chart.points, mark.day), crowded);
    }
    out += "</svg></div><p class=\"keys\"><span><svg viewBox=\"0 0 24 4\" aria-hidden=\"true\"><path class=\"line s0\" d=\"M0 2H24\"/></svg>Close</span>";
    if chart.points.iter().any(|p| p.average.is_some()) {
        out += "<span><svg viewBox=\"0 0 24 4\" aria-hidden=\"true\"><path class=\"line s2\" d=\"M0 2H24\"/></svg>200-day average</span>";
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

/// The names under the chart, and whether they also fit a narrow window.
fn day_names(chart: &Chart) -> Vec<(NaiveDate, String, bool)> {
    let (Some(first), Some(last)) = (chart.points.first(), chart.points.last()) else {
        return Vec::new();
    };
    let span = (last.day - first.day).num_days();
    if span <= 45 {
        let weeks = chart.points.iter().step_by(5).enumerate();
        return weeks
            .map(|(i, p)| (p.day, p.day.format("%-d %b").to_string(), i % 2 == 0))
            .collect();
    }
    let every = match span {
        ..=200 => 1,
        201..=400 => 2,
        401..=1_200 => 6,
        _ => 12,
    };
    let months = (first.day.year()..=last.day.year())
        .flat_map(|year| (1..=12).filter_map(move |m| NaiveDate::from_ymd_opt(year, m, 1)))
        .filter(|day| (day.month0() % every == 0) && first.day < *day && *day < last.day);
    // A name at the very edge would be cut off.
    let edge = (span / 25).max(3);
    let fits = months
        .filter(|day| (*day - first.day).num_days() > edge && (last.day - *day).num_days() > edge);
    fits.enumerate()
        .map(|(i, day)| {
            let name = if day.month() == 1 {
                day.format("%Y")
            } else {
                day.format("%b")
            };
            (day, name.to_string(), i % 2 == 0)
        })
        .collect()
}

/// The same numbers as a table. The script reads the chart from it too.
fn table(chart: &Chart, share: &Share, scale: &Scale) -> String {
    let mut on: BTreeMap<usize, Vec<&Mark>> = BTreeMap::new();
    for mark in &chart.marks {
        // In a chart of weeks or months, a mark belongs to the next point.
        let at = chart.points.partition_point(|p| p.day < mark.day);
        on.entry(at.min(chart.points.len() - 1))
            .or_default()
            .push(mark);
    }
    let mut out = String::from(
        "<details class=\"as-table\" data-id=\"table\"><summary>The same as a table</summary><div class=\"scroll\"><table class=\"points\"><thead><tr><th>Day</th><th>Close</th><th>200-day average</th><th>What happened</th></tr></thead><tbody>",
    );
    for (i, point) in chart.points.iter().enumerate().rev() {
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
        let _ = write!(
            out,
            "<tr data-x=\"{:.2}\"><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            scale.x(point.day),
            long(point.day),
            esc(&shown(point.close, share.currency)),
            average.map_or_else(String::new, |a| esc(&shown(a, share.currency))),
            what.join("; ")
        );
    }
    out + "</tbody></table></div></details>"
}
