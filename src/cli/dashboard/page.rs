//! The dashboard as finished HTML, so that every sentence and every escape is in one tested place.

use super::facts::{Market, Next, State, Tested, View};
use super::limits::{Account, Paper};
use crate::cli::broker::{APART, Held};
use chrono::{DateTime, Datelike, Local, NaiveDate, NaiveTime};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::fmt::Write as _;
use stockwise_engine::insights::{Bar, Curve, Group, Insight, Kind, money, share_text};
use stockwise_types::Currency;

/// Lines of the attention list shown before "and 2 more".
const SHOWN: usize = 3;
/// The only address outside this computer on the page: a link, never loaded by itself.
const LIMITS: &str =
    "https://github.com/iamsaquib8/stockwise/blob/main/docs/backtesting.md#current-limits";

/// The views that have a place in the navigation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Place {
    Today,
    Holdings,
    Screens,
    /// One of the holdings.
    Share,
    Paper,
    /// One of the paper strategies.
    Strategy,
    Backtests,
}

const PLACES: [(Place, &str, &str); 5] = [
    (Place::Today, "./", "Today"),
    (Place::Holdings, "holdings", "Holdings"),
    (Place::Screens, "screens", "Screens"),
    (Place::Paper, "paper", "Paper"),
    (Place::Backtests, "backtests", "Backtests"),
];

/// The first page.
pub(super) fn page(view: &View) -> String {
    shell(Place::Today, "content", view, &content(view))
}

/// A whole page around `content`, which the script asks for again at `from`.
pub(super) fn shell(place: Place, from: &str, view: &View, content: &str) -> String {
    let mut nav = String::new();
    for (i, (each, address, name)) in PLACES.iter().enumerate() {
        let here = match (each, place) {
            (Place::Holdings, Place::Share) | (Place::Paper, Place::Strategy) => {
                " aria-current=\"true\""
            }
            _ if *each == place => " aria-current=\"page\"",
            _ => "",
        };
        let _ = write!(
            nav,
            "<a href=\"{address}\" data-key=\"{}\"{here}>{name}</a>",
            i + 1
        );
    }
    let mut found: String = PLACES
        .iter()
        .map(|(_, address, name)| format!("<li><a href=\"{address}\"><b>{name}</b></a></li>"))
        .collect();
    for share in &view.shares {
        let _ = write!(
            found,
            "<li><a href=\"share?n={}\"><b>{}</b></a></li>",
            share.number,
            esc(&share.symbol)
        );
    }
    format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <meta name=\"color-scheme\" content=\"light dark\">\n<title>StockWise</title>\n\
         <link rel=\"stylesheet\" href=\"app.css\">\n<script src=\"app.js\"></script>\n\
         </head>\n<body>\n<p id=\"stopped\" role=\"alert\" hidden>StockWise has stopped, so these \
         numbers no longer change. Run <code>stockwise dashboard</code> again: it opens a new page.</p>\n\
         <div class=\"band top\"><div class=\"wrap\"><b>StockWise</b><nav aria-label=\"Views\">{nav}</nav>\
         <div class=\"tools\" hidden><button type=\"button\" id=\"find\">Find <kbd>/</kbd></button>\
         <button type=\"button\" id=\"hide\" aria-pressed=\"false\">Hide amounts <kbd>h</kbd></button>\
         <button type=\"button\" id=\"theme\">Light or dark <kbd>t</kbd></button>\
         <button type=\"button\" id=\"help\">Keys <kbd>?</kbd></button></div></div></div>\n\
         <main id=\"content\" data-from=\"{}\">{content}</main>\n\
         <p id=\"said\" class=\"quiet\" aria-live=\"polite\"></p>\n<footer class=\"wrap\">\
         <p>This page runs on your computer and only reads. It cannot place orders. Holdings are as \
         typed in stockwise.toml or imported. Educational software, not financial advice.</p>\
         <noscript><p>Reload the page for new prices.</p></noscript></footer>\n\
         <dialog id=\"finder\" aria-label=\"Find\"><input type=\"search\" aria-label=\"Find a share or a view\" \
         placeholder=\"A share or a view\"><ul>{found}</ul><p hidden>Nothing fits.</p></dialog>\n\
         <dialog id=\"keys\" aria-label=\"Keys\"><h2>Keys</h2><dl class=\"facts\">\
         <dt><kbd>1</kbd> to <kbd>5</kbd></dt><dd>open a view</dd><dt><kbd>/</kbd></dt><dd>find a share</dd>\
         <dt><kbd>j</kbd> <kbd>k</kbd></dt><dd>move down and up, <kbd>Enter</kbd> opens</dd>\
         <dt><kbd>[</kbd> <kbd>]</kbd></dt><dd>shorter or longer period of a share</dd>\
         <dt><kbd>←</kbd> <kbd>→</kbd></dt><dd>read a chart that has the focus</dd>\
         <dt><kbd>h</kbd></dt><dd>hide your amounts, to show the screen to others</dd>\
         <dt><kbd>t</kbd></dt><dd>light or dark</dd><dt><kbd>r</kbd></dt><dd>refresh</dd>\
         <dt><kbd>Esc</kbd></dt><dd>close this, or go back from a share, a strategy or a backtest</dd></dl>\
         <button type=\"button\" class=\"copy\">Close</button></dialog>\n</body>\n</html>\n",
        esc(from),
    )
}

/// The top of each view: where the prices are from.
pub(super) fn markets(view: &View) -> String {
    let mut out = String::from("<div class=\"band\"><div class=\"wrap\"><header>");
    for market in &view.markets {
        out += &market_text(market);
    }
    out + "</header>"
}

/// What a refresh of the first page replaces.
pub(super) fn content(view: &View) -> String {
    let mut out = markets(view);
    let groups = view.changes.groups.iter();
    let moves: String = groups.map(|g| group_html(g, view)).collect();
    let _ = write!(
        out,
        "<div class=\"hero{}\"><section><h1>{}</h1><p>{}</p></section>",
        if moves.is_empty() { " alone" } else { "" },
        told(&view.changes.headline),
        told(&view.changes.detail)
    );
    if !moves.is_empty() {
        let percents = esc(&view.changes.percents);
        let _ = write!(
            out,
            "<section class=\"moves\">{moves}<p class=\"percents\">{percents}</p></section>"
        );
    }
    out += "</div></div></div>";
    if view.state != State::FirstRun || !view.attention.is_empty() {
        out += &attention(view);
    }
    for note in &view.source_notes {
        let _ = write!(
            out,
            "<div class=\"wrap\"><p class=\"note\">{}.</p></div>",
            esc(note)
        );
    }
    if let Some(held) = &view.broker {
        out += &broker(held);
    }
    if let Some(risk) = &view.risk {
        out += &risk_html(risk);
    }
    out += &paper(view);
    if !view.upcoming_dividends.is_empty() {
        out += &upcoming_dividends_html(&view.upcoming_dividends);
    }
    if let Some(tested) = &view.test {
        out += &strategy(tested);
    }
    #[cfg(feature = "personal")]
    {
        out += &ipo_radar();
    }
    out += &next(view.state, &view.next);
    out
}

fn upcoming_dividends_html(upcoming: &[super::facts::UpcomingExDate]) -> String {
    let mut out = String::from("<section class=\"card\"><h2>Upcoming ex-dividend dates</h2><ul>");
    for item in upcoming.iter().take(5) {
        let _ = write!(
            out,
            "<li>{} &mdash; {} ({} {} / unit)</li>",
            esc(&item.ex_date.to_string()),
            esc(&item.symbol),
            esc(&item.amount.normalize().to_string()),
            esc(item.currency.code()),
        );
    }
    out.push_str("</ul></section>");
    out
}

#[cfg(feature = "personal")]
fn ipo_radar() -> String {
    let entries = crate::cli::ipo::post_listing_radar_entries();
    render_ipo_radar(&entries)
}

#[cfg(feature = "personal")]
fn render_ipo_radar(entries: &[stockwise_personal::ipo::PostListingEntry]) -> String {
    if entries.is_empty() {
        return String::new();
    }
    let mut rows = String::new();
    for entry in entries.iter().take(10) {
        render_ipo_row(&mut rows, entry);
    }
    let mut alert_rows = String::new();
    for entry in entries.iter().skip(10) {
        if entry
            .lockin
            .as_ref()
            .is_some_and(|l| l.alert.is_actionable())
        {
            render_ipo_row(&mut alert_rows, entry);
        }
    }
    let alerts_block = if alert_rows.is_empty() {
        String::new()
    } else {
        format!(
            "<h3>Actionable Anchor Lock-In Alerts (Earlier Listings)</h3>\
             <table><thead><tr><th>Symbol</th><th>Listed</th><th>Issue</th><th>Open</th><th>Current</th><th>Anchor Lock-In</th></tr></thead>\
             <tbody>{alert_rows}</tbody></table>"
        )
    };
    format!(
        "<section class=\"band\"><div class=\"wrap\"><h2>Recent IPOs &amp; Anchor Lock-In Radar</h2>\
         <p class=\"quiet\">Factual tracking only — not investment advice or apply/avoid recommendations.</p>\
         <table><thead><tr><th>Symbol</th><th>Listed</th><th>Issue</th><th>Open</th><th>Current</th><th>Anchor Lock-In</th></tr></thead>\
         <tbody>{rows}</tbody></table>{alerts_block}</div></section>"
    )
}

#[cfg(feature = "personal")]
fn render_ipo_row(rows: &mut String, entry: &stockwise_personal::ipo::PostListingEntry) {
    let label = entry.symbol.as_deref().unwrap_or(&entry.id);
    let issue = entry
        .issue_price
        .map(|p| p.to_string())
        .unwrap_or_else(|| "-".to_string());
    let open = entry
        .listing_open_price
        .map(|p| p.to_string())
        .unwrap_or_else(|| "-".to_string());
    let current = entry
        .current_price
        .map(|p| p.to_string())
        .unwrap_or_else(|| "-".to_string());
    let lockin = entry
        .lockin
        .as_ref()
        .map(|l| {
            format!(
                "30d: {} / 90d: {} ({})",
                l.day30_expiry,
                l.day90_expiry,
                l.alert.label()
            )
        })
        .unwrap_or_else(|| "no anchor lock-in".to_string());
    let _ = write!(
        rows,
        "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
        esc(label),
        esc(&entry.listing_date.to_string()),
        esc(&issue),
        esc(&open),
        esc(&current),
        esc(&lockin),
    );
}

fn market_text(market: &Market) -> String {
    format!(
        "<span class=\"{}\">{} {}</span>",
        if market.moving { "moving" } else { "still" },
        esc(market.name),
        esc(&market.text)
    )
}

fn group_html(group: &Group, view: &View) -> String {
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
        out += &bar_html(bar, group, &scale, view);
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

fn bar_html(bar: &Bar, group: &Group, scale: &Scale, view: &View) -> String {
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
                signed(amount, &hidden(&money(amount, group.currency))),
            )
        }
        None if view.state == State::Loading => ("<i></i>".into(), "getting price".into()),
        None => ("<i></i>".into(), "left out".into()),
    };
    let part = bar
        .pct_of_total
        .map_or_else(String::new, |p| share_text(p, 1));
    format!(
        "<li><details data-id=\"bar {0}\"><summary><b>{0}</b>{drawing}<span class=\"part\">{part}</span><span class=\"amount\">{amount}</span></summary><p>{1}{2}</p></details></li>",
        esc(&bar.symbol),
        told(&bar.why),
        link(view, &bar.symbol)
    )
}

/// The way to the page of a share, when it has one.
fn link(view: &View, symbol: &str) -> String {
    let share = view.shares.iter().find(|s| s.symbol == symbol);
    share.map_or_else(String::new, |share| {
        let (number, symbol) = (share.number, esc(symbol));
        format!(" <a href=\"share?n={number}\">{symbol}: price over time, trades and signals</a>")
    })
}

fn direction(amount: Decimal) -> &'static str {
    match (amount.is_zero(), amount.is_sign_negative()) {
        (true, _) => "flat",
        (_, true) => "down",
        (_, false) => "up",
    }
}

/// Sign and arrow, because colour alone does not reach everyone.
pub(super) fn signed(amount: Decimal, text: &str) -> String {
    match direction(amount) {
        "down" => format!("<i class=\"down\">▼</i> −{text}"),
        "up" => format!("<i class=\"up\">▲</i> +{text}"),
        _ => text.to_string(),
    }
}

fn risk_html(risk: &stockwise_engine::risk_radar::RiskReport) -> String {
    if risk.by_currency.is_empty() {
        return String::new();
    }
    let mut out = String::from("<section class=\"wrap risk\"><h2>Sector exposure &amp; risk</h2>");
    for section in &risk.by_currency {
        let bench = section.benchmark.as_deref().unwrap_or("none");
        let beta = section
            .portfolio_beta
            .map_or_else(|| "n/a".into(), |b| format!("{b:.2}"));
        let corr = section
            .portfolio_correlation
            .map_or_else(|| "n/a".into(), |c| format!("{c:.2}"));
        let _ = write!(
            out,
            "<div class=\"risk-currency\"><h3>{} ({} holdings)</h3>\
             <p class=\"small\">Top-5: {:.2}% · Benchmark: {} · Beta: {} · Corr: {}</p>\
             <ul class=\"sectors\">",
            esc(&section.currency.to_string()),
            section.holding_count,
            section.top5_pct,
            esc(bench),
            esc(&beta),
            esc(&corr)
        );
        for s in &section.sectors {
            let width = s.weight_pct.to_f64().unwrap_or(0.0).clamp(0.0, 100.0);
            let cls = if s.breached { "fill near" } else { "fill" };
            let flag = if s.breached { " (cap breached)" } else { "" };
            let _ = write!(
                out,
                "<li><div class=\"sector-label\"><span>{}{}</span><span>{:.1}%</span></div>\
                 <svg viewBox=\"0 0 100 8\" preserveAspectRatio=\"none\" aria-hidden=\"true\">\
                 <rect class=\"{cls}\" x=\"0\" y=\"0\" width=\"{width:.1}\" height=\"8\"/></svg></li>",
                esc(&s.sector),
                flag,
                s.weight_pct
            );
        }
        out += "</ul>";
        if !section.top_contributors.is_empty() {
            let _ = write!(
                out,
                "<p class=\"small\">Top risk contributors (weight × beta): {}.</p>",
                esc(&section.top_contributors.join(", "))
            );
        }
        out += "</div>";
    }
    out += "</section>";
    out
}

fn attention(view: &View) -> String {
    let mut out =
        String::from("<section class=\"wrap attention\"><h2>What needs my attention?</h2>");
    if view.attention.is_empty() {
        if view.state == State::Loading {
            out += "<p>This fills in when the prices arrive.</p>";
        } else {
            let checked = esc(&view.checked);
            let _ = write!(
                out,
                "<p>Nothing needs you right now. Checked at {checked}.</p>"
            );
        }
        return out + "</section>";
    }
    let (first, more) = view.attention.split_at(view.attention.len().min(SHOWN));
    out += "<ul>";
    out.extend(first.iter().map(|i| insight(i, view)));
    out += "</ul>";
    if !more.is_empty() {
        let _ = write!(
            out,
            "<details class=\"more\" data-id=\"more\"><summary>and {} more</summary><ul>",
            more.len()
        );
        out.extend(more.iter().map(|i| insight(i, view)));
        out += "</ul></details>";
    }
    out + "</section>"
}

fn insight(insight: &Insight, view: &View) -> String {
    let (class, mark, word) = match insight.kind {
        Kind::Fix => ("fix", "◆", "Fix"),
        Kind::Limit => ("limit", "▲", "Limit"),
        Kind::Look => ("look", "○", "Look"),
    };
    format!(
        "<li><details data-id=\"{}\"><summary><span class=\"kind {class}\"><i>{mark}</i> {word}</span><strong>{} <span>{}</span></strong><span class=\"age\">{}</span></summary><p>{}{}</p></details></li>",
        esc(&insight.id),
        told(&insight.fact),
        told(&insight.compare),
        esc(&insight.age),
        told(&insight.detail),
        insight
            .id
            .split_once(' ')
            .map_or_else(String::new, |(_, symbol)| link(view, symbol))
    )
}

/// What the broker holds, in a part of its own.
fn broker(held: &Held) -> String {
    let mut out = String::from(
        "<section class=\"broker\"><div class=\"wrap\"><h2>At your broker <em>From OpenAlgo</em></h2>",
    );
    let end = "</div></section>";
    let shares = match &held.shares {
        Ok(shares) if shares.is_empty() => {
            return out + "<p>OpenAlgo reports no holdings.</p>" + end;
        }
        Ok(shares) => shares,
        Err(why) => {
            let _ = write!(out, "<p>Not shown: {}.</p>{end}", esc(why));
            return out;
        }
    };
    let inr = |amount: Option<Decimal>| {
        amount.map_or_else(|| "no price".into(), |a| money(a, Currency::INR))
    };
    out += "<table><thead><tr><th>Share</th><th>Quantity</th><th>Value</th><th>Of total</th><th>Today</th></tr></thead><tbody>";
    for (share, part) in shares.iter().zip(held.parts()) {
        let day = share.day().map_or_else(String::new, |d| {
            signed(d, &hidden(&money(d.abs(), Currency::INR)))
        });
        let _ = write!(
            out,
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{day}</td></tr>",
            esc(share.id.symbol()),
            hidden(&share.qty.normalize().to_string()),
            told(&inr(share.value())),
            part.map_or_else(String::new, |p| share_text(p, 1))
        );
    }
    let (value, day, missing) = held.total();
    let day = day.map_or_else(String::new, |d| {
        signed(d, &hidden(&money(d.abs(), Currency::INR)))
    });
    let _ = write!(
        out,
        "</tbody><tfoot><tr><td>Together</td><td></td><td>{}</td><td></td><td>{day}</td></tr></tfoot></table>",
        told(&money(value, Currency::INR))
    );
    if missing > 0 {
        let _ = write!(out, "<p>Without {missing} that have no price here.</p>");
    }
    if let Some(prices) = held.prices(&Local) {
        let _ = write!(out, "<p>Prices: {}.</p>", esc(&prices));
    }
    let _ = write!(out, "<p>{APART}.</p>{end}");
    out
}

fn paper(view: &View) -> String {
    let which = view.account.as_ref();
    let which = which.map(|name| format!(", account {}", esc(name)));
    let mut open = format!(
        "<section class=\"paper\"><div class=\"wrap\"><h2>Am I within my limits? <em>Paper money{}</em></h2>",
        which.unwrap_or_default()
    );
    if let Some(other) = view.other_accounts.first() {
        let _ = write!(
            open,
            "<p class=\"small\">Your other paper accounts, which are not in here: {}. To see one: \
             <code>stockwise dashboard --account {}</code></p>",
            esc(&view.other_accounts.join(", ")),
            esc(other)
        );
    }
    match &view.paper {
        // The first run already offers to practise.
        Account::None if view.state == State::FirstRun => String::new(),
        Account::None => format!(
            "{open}<p>You have no paper account yet. <code>stockwise order buy AAPL 5 --dry-run</code> \
             shows what an order would cost.</p></div></section>"
        ),
        Account::Unreadable(why) => {
            format!(
                "{open}<p class=\"answer\">Not known: {}.</p></div></section>",
                esc(why)
            )
        }
        Account::Open(paper) => format!("{open}{}</div></section>", paper_open(paper)),
    }
}

fn paper_open(paper: &Paper) -> String {
    let fact = &paper.facts[0];
    let limit = money(fact.loss_limit, fact.currency);
    let mut out = format!("<div><div><p class=\"answer\">{}</p>", told(&paper.answer));
    out += &meter(
        &format!("Lost today, since {}", paper.since),
        fact.lost_today,
        fact.loss_limit,
        &match fact.lost_today {
            Some(lost) => format!("{} of {limit}", money(lost, fact.currency)),
            None => format!("waiting, limit {limit}"),
        },
    );
    let most = fact.weight_limit.normalize();
    let (name, share) = match &fact.largest {
        Some((symbol, share)) => (format!("Largest position, {symbol}"), Some(*share)),
        None => ("Largest position".into(), None),
    };
    out += &meter(
        &name,
        share,
        fact.weight_limit,
        &match (share, fact.lost_today) {
            (Some(share), _) => format!("{} of {most}%", share_text(share, 1)),
            (None, Some(_)) => format!("none of {most}%"),
            (None, None) => format!("waiting, limit {most}%"),
        },
    );
    for note in &paper.notes {
        let _ = write!(out, "<p class=\"small\">{}</p>", told(note));
    }
    out += "</div><table><thead><tr><th>Open on paper</th><th>Value</th><th>Gain</th></tr></thead><tbody>";
    for held in &paper.positions {
        let gain = held.gain.as_ref();
        let _ = write!(
            out,
            "<tr><td>{}</td><td>{}</td><td>{}</td></tr>",
            held.name.split_once(", ").map_or_else(
                || esc(&held.name),
                |(symbol, qty)| format!("{}, {}", esc(symbol), hidden(qty)),
            ),
            held.value
                .as_deref()
                .map_or_else(|| "waiting".into(), hidden),
            gain.map_or_else(String::new, |(amount, text)| {
                let text = signed(*amount, &esc(text));
                format!("<span class=\"m\"><i>{text}</i></span>")
            })
        );
    }
    let _ = write!(
        out,
        "<tr><td>Cash</td><td colspan=\"2\">{}</td></tr>",
        told(&paper.cash.join(" and "))
    );
    if !paper.waiting.is_empty() {
        let _ = write!(
            out,
            "<tr><td>Waiting orders</td><td colspan=\"2\">{}</td></tr>",
            hidden(&paper.waiting.join(", "))
        );
    }
    out + "</tbody></table></div><p class=\"small\">Paper money is never added to your holdings. \
           The limits are in [risk] in stockwise.toml, and hold for each currency.</p>"
}

fn meter(name: &str, amount: Option<Decimal>, limit: Decimal, text: &str) -> String {
    let share = amount.and_then(|a| a.checked_div(limit)?.to_f64());
    let share = share.unwrap_or(0.0).clamp(0.0, 1.0) * 1000.0;
    let class = if share >= 800.0 { "near" } else { "fill" };
    format!(
        "<div class=\"meter\"><p><span>{}</span><b>{}</b></p><svg viewBox=\"0 0 1000 10\" \
         preserveAspectRatio=\"none\" aria-hidden=\"true\"><rect class=\"{class}\" width=\"{share:.0}\" \
         height=\"10\"/></svg></div>",
        esc(name),
        told(text)
    )
}

fn strategy(tested: &Tested) -> String {
    let verdict = &tested.verdict;
    let mut out = format!(
        "<section class=\"wrap strategy\"><h2>Is my strategy better than holding?</h2>\
         <div><div><p class=\"answer\">{}</p><p>{}</p>",
        esc(&verdict.answer),
        told(&verdict.compare)
    );
    if !verdict.luck.is_empty() {
        let _ = write!(out, "<p>{}</p>", esc(&verdict.luck));
    }
    let _ = write!(
        out,
        "<p class=\"small\">Tested {} with past prices, not real trades. \
         <a href=\"{LIMITS}\" rel=\"noreferrer\" target=\"_blank\">What a backtest cannot show</a></p><p class=\"small\"><a href=\"backtests\">All saved backtests</a></p></div>",
        esc(&tested.when)
    );
    out += &chart(&tested.fact.curves);
    out + "</div></section>"
}

/// The strategy, holding and the index on one scale. The numbers are also in the text beside it.
fn chart(curves: &[Curve]) -> String {
    const LEFT: f64 = 64.0;
    const RIGHT: f64 = 590.0;
    const TOP: f64 = 12.0;
    const BOTTOM: f64 = 232.0;
    let curves: Vec<&Curve> = curves
        .iter()
        .filter(|c| c.points.len() > 1 && c.points.iter().all(|(_, p)| p.is_finite()))
        .take(3)
        .collect();
    let all = || curves.iter().flat_map(|c| c.points.iter());
    let (Some(first), Some(last)) = (all().map(|p| p.0).min(), all().map(|p| p.0).max()) else {
        return String::new();
    };
    let high = all().map(|p| p.1).fold(0.0, f64::max);
    let low = all().map(|p| p.1).fold(0.0, f64::min);
    let step = nice_step(high - low);
    let (low, high) = ((low / step).floor() * step, (high / step).ceil() * step);
    if first >= last || high <= low {
        return String::new();
    }
    let x = |t: i64| LEFT + (t - first) as f64 / (last - first) as f64 * (RIGHT - LEFT);
    let y = |p: f64| BOTTOM - (p - low) / (high - low) * (BOTTOM - TOP);
    let mut out = String::from(
        "<figure><svg viewBox=\"0 0 600 262\" role=\"img\" aria-label=\"Return over time\">",
    );
    let lines = ((high - low) / step).round() as i32;
    for i in 0..=lines {
        let level = low + f64::from(i) * step;
        let _ = write!(
            out,
            "<path class=\"grid\" d=\"M{LEFT} {0:.1}H{RIGHT}\"/><text class=\"end\" x=\"56\" y=\"{1:.1}\">{2}</text>",
            y(level),
            y(level) + 5.0,
            percent(level)
        );
    }
    for year in years(first, last) {
        let _ = write!(
            out,
            "<text class=\"mid\" x=\"{:.1}\" y=\"254\">{}</text>",
            x(year.1),
            year.0
        );
    }
    // The strategy is drawn last, on top.
    for (i, curve) in curves.iter().enumerate().rev() {
        let points: Vec<String> = curve
            .points
            .iter()
            .map(|(t, p)| format!("{:.1},{:.1}", x(*t), y(*p)))
            .collect();
        let _ = write!(
            out,
            "<polyline class=\"line s{i}\" points=\"{}\"/>",
            points.join(" ")
        );
    }
    out += "</svg><figcaption>";
    for (i, curve) in curves.iter().enumerate() {
        let end = curve.points.last().map_or(0.0, |p| p.1);
        let _ = write!(
            out,
            "<span><svg viewBox=\"0 0 24 4\" aria-hidden=\"true\"><path class=\"line s{i}\" d=\"M0 2H24\"/></svg>{} {}</span>",
            esc(&curve.name),
            percent(end)
        );
    }
    out + "</figcaption></figure>"
}

fn percent(value: f64) -> String {
    match value.round() {
        0.0 => "0%".into(),
        v if v < 0.0 => format!("−{:.0}%", v.abs()),
        v => format!("+{v:.0}%"),
    }
}

/// A round step that gives three to six lines.
fn nice_step(span: f64) -> f64 {
    let rough = (span / 5.0).max(0.2);
    let unit = 10_f64.powf(rough.log10().floor());
    let step = [1.0, 2.0, 5.0, 10.0]
        .into_iter()
        .find(|m| rough <= m * unit)
        .unwrap_or(10.0);
    (step * unit).max(1.0)
}

/// The first day of each year in the range, at most six of them.
fn years(first: i64, last: i64) -> Vec<(i32, i64)> {
    let year = |t| DateTime::from_timestamp(t, 0).map_or(1970, |d| d.year());
    let starts: Vec<(i32, i64)> = (year(first)..=year(last))
        .filter_map(|y| {
            let day = NaiveDate::from_ymd_opt(y, 1, 1)?;
            Some((y, day.and_time(NaiveTime::MIN).and_utc().timestamp()))
        })
        .filter(|(_, t)| (first..=last).contains(t))
        .collect();
    let every = starts.len().div_ceil(6).max(1);
    starts.into_iter().step_by(every).collect()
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

/// [`esc`] with every amount and every number of shares marked, so that one key hides them all.
pub(super) fn told(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 64);
    let mut rest = raw;
    while !rest.is_empty() {
        let own = own_number(rest, raw[..raw.len() - rest.len()].chars().next_back());
        if own > 0 {
            let _ = write!(out, "{}", hidden(&rest[..own]));
            rest = &rest[own..];
        } else {
            let next = rest.chars().next().map_or(1, char::len_utf8);
            out += &esc(&rest[..next]);
            rest = &rest[next..];
        }
    }
    out
}

/// `text`, which the reader can hide.
pub(super) fn hidden(text: &str) -> String {
    format!("<span class=\"m\"><i>{}</i></span>", esc(text))
}

/// A gain or a loss, which the reader can hide. Its arrow goes away too: next to a price it tells whether the cost
/// was higher.
pub(super) fn change(amount: Decimal, currency: Currency) -> String {
    let text = signed(amount, &esc(&money(amount.abs(), currency)));
    format!("<span class=\"m\"><i>{text}</i></span>")
}

/// `raw` with every number hidden except days and percents, because a reason can name numbers of shares.
pub(super) fn without_numbers(raw: &str) -> String {
    let mut out = String::new();
    let mut rest = raw;
    while let Some(at) = rest.find(|c: char| c.is_ascii_digit()) {
        let (before, from) = rest.split_at(at);
        out += &esc(before);
        let part_of_number = |c: char| c.is_ascii_digit() || matches!(c, '.' | ',' | '-' | ':');
        let end = from.find(|c| !part_of_number(c)).unwrap_or(from.len());
        let number = from[..end].trim_end_matches(['.', ',', '-', ':']);
        rest = &from[number.len()..];
        let in_name = before.ends_with(|c: char| c.is_alphanumeric());
        let stays = in_name || rest.starts_with('%') || number.parse::<NaiveDate>().is_ok();
        out += &if stays { esc(number) } else { hidden(number) };
    }
    out + &esc(rest)
}

/// The length of an amount such as `₹5,096` or `AUD 12`, or of the number in `10 shares`, at the start of `text`.
fn own_number(text: &str, before: Option<char>) -> usize {
    let digits = |text: &str| -> usize {
        let of_number = |c: char| c.is_ascii_digit() || c == ',' || c == '.';
        let end = text.find(|c| !of_number(c)).unwrap_or(text.len());
        text[..end].trim_end_matches([',', '.']).len()
    };
    if before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '.' || c == ',') {
        return 0;
    }
    let sign = text.chars().next().filter(|c| "₹$€£".contains(*c));
    let stablecoins = ["USDT", "USDC", "BUSD", "FDUSD"];
    let code = text.find(' ').map_or("", |end| &text[..end]);
    let is_code = code.len() == 3 && code.bytes().all(|b| b.is_ascii_uppercase());
    let name = match sign {
        Some(sign) => sign.len_utf8(),
        None if is_code || stablecoins.contains(&code) => code.len() + 1,
        None => 0,
    };
    let number = digits(&text[name..]);
    let after = &text[name + number..];
    let counted = [" share", " unit"].iter().any(|w| after.starts_with(w));
    if number > 0 && text[name..].starts_with(|c: char| c.is_ascii_digit()) && (name > 0 || counted)
    {
        name + number
    } else {
        0
    }
}

/// Make `raw` safe in HTML text and in quoted attributes.
pub(super) fn esc(raw: &str) -> String {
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
pub(crate) mod tests;
