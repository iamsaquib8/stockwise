//! The dashboard as finished HTML, so that every sentence and every escape is in one tested place.

use super::facts::{Market, Next, State, View};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::fmt::Write as _;
use stockwise_engine::insights::{Bar, Group, Insight, Kind, money};

/// Lines of the attention list shown before "and 2 more".
const SHOWN: usize = 3;

/// The whole page.
pub(super) fn page(view: &View) -> String {
    format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <meta name=\"color-scheme\" content=\"light dark\">\n<title>StockWise</title>\n\
         <link rel=\"stylesheet\" href=\"app.css\">\n<script src=\"app.js\" defer></script>\n\
         </head>\n<body>\n<p id=\"stopped\" role=\"alert\" hidden>StockWise has stopped, so these \
         numbers no longer change. Start it again with <code>stockwise dashboard</code>.</p>\n\
         <main id=\"content\">{}</main>\n\
         <p id=\"said\" class=\"quiet\" aria-live=\"polite\"></p>\n<footer class=\"wrap\">\
         <p>This page runs on your computer and only reads. It cannot place orders. Holdings are as \
         typed in stockwise.toml. Educational software, not financial advice.</p>\
         <noscript><p>Reload the page for new prices.</p></noscript>\
         <p><kbd>j</kbd> <kbd>k</kbd> move, <kbd>Enter</kbd> opens, <kbd>r</kbd> refreshes, \
         <kbd>?</kbd> shows the keys.</p></footer>\n</body>\n</html>\n",
        content(view)
    )
}

/// What a refresh replaces.
pub(super) fn content(view: &View) -> String {
    let mut out = String::from("<div class=\"band\"><div class=\"wrap\"><header><b>StockWise</b>");
    for market in &view.markets {
        out += &market_text(market);
    }
    let groups = view.changes.groups.iter();
    let moves: String = groups.map(|g| group_html(g, view.state)).collect();
    let _ = write!(
        out,
        "</header><div class=\"hero{}\"><section><h1>{}</h1><p>{}</p></section>",
        if moves.is_empty() { " alone" } else { "" },
        esc(&view.changes.headline),
        esc(&view.changes.detail)
    );
    if !moves.is_empty() {
        let _ = write!(out, "<section class=\"moves\">{moves}</section>");
    }
    out += "</div></div></div>";
    if view.state != State::FirstRun {
        out += &attention(view);
    }
    out += &next(view.state, &view.next);
    out
}

fn market_text(market: &Market) -> String {
    format!(
        "<span class=\"{}\">{} {}</span>",
        if market.moving { "moving" } else { "still" },
        esc(market.name),
        esc(&market.text)
    )
}

fn group_html(group: &Group, state: State) -> String {
    if group.bars.is_empty() {
        return String::new();
    }
    let amounts = || {
        group
            .bars
            .iter()
            .filter_map(|b| b.amount?.to_f64())
            .filter(|a| a.is_finite())
    };
    let top = amounts().fold(0.0, f64::max);
    let bottom = amounts().fold(0.0, f64::min);
    let scale = Scale { top, bottom };
    let mut out = format!("<h2>{}</h2><ul>", esc(&group.title));
    for bar in &group.bars {
        out += &bar_html(bar, group, &scale, state);
    }
    out + "</ul>"
}

/// Where amounts go on a line 1000 units wide, with zero at the same place for every bar.
struct Scale {
    top: f64,
    bottom: f64,
}

impl Scale {
    fn at(&self, amount: f64) -> f64 {
        let span = self.top - self.bottom;
        if span > 0.0 {
            10.0 + (amount - self.bottom) / span * 980.0
        } else {
            10.0
        }
    }
}

fn bar_html(bar: &Bar, group: &Group, scale: &Scale, state: State) -> String {
    let (drawing, amount) = match bar.amount {
        Some(amount) => {
            let zero = scale.at(0.0);
            let end = scale.at(amount.to_f64().unwrap_or(0.0));
            let width = (end - zero)
                .abs()
                .max(if amount.is_zero() { 0.0 } else { 6.0 });
            let left = if amount.is_sign_negative() {
                zero - width
            } else {
                zero
            };
            (
                format!(
                    "<svg viewBox=\"0 0 1000 10\" preserveAspectRatio=\"none\" aria-hidden=\"true\">\
                     <rect class=\"{}\" x=\"{left:.1}\" y=\"0\" width=\"{width:.1}\" height=\"10\"/>\
                     <rect class=\"zero\" x=\"{zero:.1}\" y=\"-6\" width=\"2\" height=\"22\"/></svg>",
                    direction(amount)
                ),
                signed(amount, &money(amount, group.currency)),
            )
        }
        None if state == State::Loading => ("<i></i>".into(), "getting price".into()),
        None => ("<i></i>".into(), "left out".into()),
    };
    format!(
        "<li><details data-id=\"bar {0}\"><summary><b>{0}</b>{drawing}<span class=\"amount\">{amount}</span></summary><p>{1}</p></details></li>",
        esc(&bar.symbol),
        esc(&bar.why)
    )
}

fn direction(amount: Decimal) -> &'static str {
    match (amount.is_zero(), amount.is_sign_negative()) {
        (true, _) => "flat",
        (_, true) => "down",
        (_, false) => "up",
    }
}

/// Sign and arrow, because colour alone does not reach everyone.
fn signed(amount: Decimal, text: &str) -> String {
    match direction(amount) {
        "down" => format!("<i class=\"down\">▼</i> −{text}"),
        "up" => format!("<i class=\"up\">▲</i> +{text}"),
        _ => text.to_string(),
    }
}

fn attention(view: &View) -> String {
    let mut out =
        String::from("<section class=\"wrap attention\"><h2>What needs my attention?</h2>");
    if view.attention.is_empty() {
        out += if view.state == State::Loading {
            "<p>This fills in when the prices arrive.</p>"
        } else {
            "<p>Nothing needs you right now.</p>"
        };
        return out + "</section>";
    }
    let (first, more) = view.attention.split_at(view.attention.len().min(SHOWN));
    out += "<ul>";
    out.extend(first.iter().map(insight));
    out += "</ul>";
    if !more.is_empty() {
        let _ = write!(
            out,
            "<details class=\"more\" data-id=\"more\"><summary>and {} more</summary><ul>",
            more.len()
        );
        out.extend(more.iter().map(insight));
        out += "</ul></details>";
    }
    out + "</section>"
}

fn insight(insight: &Insight) -> String {
    let (class, mark, word) = match insight.kind {
        Kind::Fix => ("fix", "◆", "Fix"),
        Kind::Limit => ("limit", "▲", "Limit"),
        Kind::Look => ("look", "○", "Look"),
    };
    // Named by its first words, which stay the same while the numbers move.
    let id: String = insight
        .fact
        .chars()
        .take_while(|c| !c.is_ascii_digit())
        .collect();
    format!(
        "<li><details data-id=\"{word} {}\"><summary><span class=\"kind {class}\"><i>{mark}</i> {word}</span><strong>{} <span>{}</span></strong><span class=\"age\">{}</span></summary><p>{}</p></details></li>",
        esc(&id),
        esc(&insight.fact),
        esc(&insight.compare),
        esc(&insight.age),
        esc(&insight.detail)
    )
}

fn next(state: State, steps: &[Next]) -> String {
    let title = if state == State::FirstRun {
        "Three ways to start"
    } else {
        "What can I do next?"
    };
    let mut out = format!("<section class=\"next\"><div class=\"wrap\"><h2>{title}</h2><ul>");
    for step in steps {
        let _ = write!(
            out,
            "<li><h3>{}</h3><pre>{}</pre><button type=\"button\" class=\"copy\">Copy</button></li>",
            esc(&step.title),
            esc(&step.copy)
        );
    }
    out + "</ul></div></section>"
}

/// Make `raw` safe in HTML text and in quoted attributes.
fn esc(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
#[path = "page_tests.rs"]
mod tests;
