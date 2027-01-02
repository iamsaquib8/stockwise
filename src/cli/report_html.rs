//! The page `backtest --report` saves: one file, no scripts, nothing loaded from the network.

use crate::cli::exchange_time::local_date;
use crate::cli::report::{self, BacktestOutput, GENERATOR, Line, Run};
use anyhow::Result;
use chrono::{DateTime, Datelike, NaiveDate};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use stockwise_engine::benchmark::{display_money, drawdowns, group_thousands, timing_sentence};
use stockwise_engine::breakdown::Sale;
use stockwise_engine::{CostModel, FillTiming, ReasonKind, closed_results};
use stockwise_types::{Currency, InstrumentId, Side};
use stockwise_venues::{TimeFrame, history::unofficial_text, venue_label};

const HOMEPAGE: &str = env!("CARGO_PKG_HOMEPAGE");
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Rows shown in the trades table, to keep a minute-bar report openable.
const MAX_ROWS: usize = 1_000;
/// Price charts on one page.
const MAX_CHARTS: usize = 20;
/// Buys and sells drawn on one of them.
const MAX_MARKS: usize = 1_000;
/// Longest curve drawn as is; a longer one keeps the extremes of each stretch.
const MAX_POINTS: usize = 1_600;

const NOT_ADVICE: &str = "StockWise is educational trading software. Nothing it shows is personalised financial, investment, trading, legal, or tax advice.";
const NOT_REGISTERED: &str = "It is not a SEBI-registered investment adviser or research analyst, \
     and it is not a registered investment adviser, broker-dealer or financial adviser in any \
     other country.";
const NO_GUARANTEE: &str = "Past performance does not guarantee future results.";
const LIMITATIONS: &str = "Simulated results have inherent limitations and do not represent \
     actual trading.";

const STYLE: &str = "
:root{color-scheme:light;--page:#f7f7f7;--card:#ffffff;--ink:#191919;--soft:#666666;--line:#e2e2e2;--s0:#257de0;--s1:#f47230;--s2:#00b894}
@media (prefers-color-scheme:dark){:root{color-scheme:dark;--page:#101010;--card:#191919;--ink:#efefef;--soft:#9c9c9c;--line:#333333;--s0:#338ced;--s1:#e76624;--s2:#00a888}}
*{box-sizing:border-box}
body{margin:0;background:var(--page);color:var(--ink);font:15px/1.5 system-ui,-apple-system,'Segoe UI',Roboto,sans-serif}
main{max-width:960px;margin:0 auto;padding:24px 16px 48px}
h1{font-size:24px;line-height:1.25;margin:0 0 4px;overflow-wrap:anywhere}
h2{font-size:17px;margin:0 0 12px}
p{margin:0 0 10px}
section{background:var(--card);border:1px solid var(--line);border-radius:8px;padding:16px;margin-top:16px}
.soft{color:var(--soft)}
.verdict{font-size:18px;font-weight:600;margin:12px 0 0}
.tiles{display:grid;grid-template-columns:repeat(auto-fit,minmax(140px,1fr));gap:12px;margin-top:16px}
.tile{background:var(--card);border:1px solid var(--line);border-radius:8px;padding:12px}
.tile b{display:block;font-size:20px;font-weight:600;overflow-wrap:anywhere}
.tile span{color:var(--soft);font-size:13px}
.scroll{overflow-x:auto}
.scroll+p{margin-top:12px}
table{border-collapse:collapse;width:100%;font-variant-numeric:tabular-nums}
th,td{padding:6px 10px;text-align:right;border-bottom:1px solid var(--line);white-space:nowrap}
th{color:var(--soft);font-weight:500;font-size:13px}
.l{text-align:left}
.months th,.months td{padding:6px 5px;font-size:13px}
.wrap td{white-space:normal;overflow-wrap:anywhere;vertical-align:top}
.wrap td:first-child{white-space:nowrap;color:var(--soft)}
.legend{display:flex;flex-wrap:wrap;gap:4px 18px;margin:0 0 8px;padding:0;list-style:none}
.key{display:inline-block;width:16px;height:3px;border-radius:2px;margin-right:6px;vertical-align:middle}
.k0{background:var(--s0)}.k1{background:var(--s1)}.k2{background:var(--s2)}
svg{display:block;width:100%;min-width:560px;height:auto}
svg text{fill:var(--soft);font-size:12px}
.grid{stroke:var(--line);stroke-width:1}
.zero{stroke:var(--soft);stroke-width:1}
.c{fill:none;stroke-width:2;stroke-linejoin:round;stroke-linecap:round}
.mb,.ms{stroke:var(--card);stroke-width:1}.mb{fill:var(--s2)}.ms{fill:var(--s1)}.buy{color:var(--s2)}.sell{color:var(--s1)}
summary{cursor:pointer;padding:6px 0;font-weight:600}
.c0{stroke:var(--s0)}.c1{stroke:var(--s1)}.c2{stroke:var(--s2)}
pre{margin:0 0 10px;padding:12px;background:var(--page);border:1px solid var(--line);border-radius:6px;white-space:pre-wrap;overflow-wrap:anywhere;font-size:13px}
ul{margin:0 0 10px;padding-left:20px}
a{color:inherit}
@media print{:root{color-scheme:light;--page:#ffffff;--card:#ffffff;--ink:#191919;--soft:#555555;--line:#dddddd;--s0:#257de0;--s1:#f47230;--s2:#00b894}
body{font-size:12px}main{max-width:none;padding:0}.scroll{overflow:visible}svg{min-width:0}section{border:0;padding:8px 0}tr,svg,.tile{break-inside:avoid}h2,.legend{break-after:avoid}.key,.k0,.k1,.k2{print-color-adjust:exact;-webkit-print-color-adjust:exact}}
";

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

fn signed(pct: f64) -> String {
    let text = format!("{pct:.2}");
    // A tiny loss would read `-0.00`.
    let text = if text == "-0.00" { "0.00" } else { &text };
    group_thousands(text) + "%"
}

/// Prices under 1 keep four significant digits.
fn price(value: Decimal, currency: Currency) -> String {
    if value.abs() < Decimal::ONE {
        value
            .round_sf(4)
            .map_or_else(|| value.to_string(), |v| v.normalize().to_string())
    } else {
        display_money(value, currency)
    }
}

/// `(time, value)` points, one per time, thinned to what a chart can show.
fn points(curve: impl Iterator<Item = (i64, f64)>) -> Vec<(f64, f64)> {
    let mut out: Vec<(f64, f64)> = Vec::new();
    for (ts, value) in curve {
        let ts = ts as f64;
        match out.last_mut() {
            Some(last) if last.0 == ts => last.1 = value,
            _ => out.push((ts, value)),
        }
    }
    if out.len() <= MAX_POINTS {
        return out;
    }
    let last = out[out.len() - 1];
    let mut thin: Vec<(f64, f64)> = out
        .chunks(out.len().div_ceil(MAX_POINTS / 2))
        .flat_map(|chunk| {
            let low = chunk.iter().copied().min_by(|a, b| a.1.total_cmp(&b.1));
            let high = chunk.iter().copied().max_by(|a, b| a.1.total_cmp(&b.1));
            let mut pair: Vec<(f64, f64)> = low.into_iter().chain(high).collect();
            pair.sort_by(|a, b| a.0.total_cmp(&b.0));
            pair.dedup();
            pair
        })
        .collect();
    if thin.last() != Some(&last) {
        thin.push(last);
    }
    thin
}

/// A round step that splits `span` into about five parts.
fn nice_step(span: f64) -> f64 {
    let rough = span / 5.0;
    let power = 10_f64.powf(rough.log10().floor());
    let factor = [1.0, 2.0, 5.0]
        .into_iter()
        .find(|f| f * power >= rough)
        .unwrap_or(10.0);
    factor * power
}

fn day_ns(day: NaiveDate) -> Option<f64> {
    let ts = day.and_hms_opt(0, 0, 0)?.and_utc().timestamp_nanos_opt()?;
    Some(ts as f64)
}

/// Labelled times along the bottom: the start of years on a long chart, else even steps.
fn time_ticks(from: f64, to: f64) -> Vec<(f64, String)> {
    let date = |ts: f64| DateTime::from_timestamp_nanos(ts as i64);
    let (first, last) = (date(from).year(), date(to).year());
    if last - first >= 2 {
        let step = ((last - first) / 9 + 1).max(1);
        return ((first + 1)..=last)
            .filter(|y| (y - first - 1) % step == 0)
            .filter_map(|y| Some((day_ns(NaiveDate::from_ymd_opt(y, 1, 1)?)?, y.to_string())))
            .collect();
    }
    const DAY: f64 = 86_400e9;
    let format = if to - from < 3.0 * DAY {
        "%m-%d %H:%M"
    } else {
        "%Y-%m-%d"
    };
    (0..5)
        .map(|i| {
            let ts = from + (to - from) * f64::from(i) / 4.0;
            (ts, date(ts).format(format).to_string())
        })
        .collect()
}

/// A buy or a sale on a price chart.
struct Mark {
    at: f64,
    price: f64,
    buy: bool,
}

/// What the numbers on the left are.
#[derive(Clone, Copy, PartialEq)]
enum Axis {
    /// Zero is always in sight.
    Percent,
    Price,
}

/// A line chart of percentages. Series keep their colour by position.
fn chart(label: &str, series: &[Vec<(f64, f64)>]) -> String {
    draw(label, series, &[], Axis::Percent)
}

fn draw(label: &str, series: &[Vec<(f64, f64)>], marks: &[Mark], axis: Axis) -> String {
    const W: f64 = 900.0;
    const H: f64 = 300.0;
    const LEFT: f64 = 58.0;
    const RIGHT: f64 = 16.0;
    const TOP: f64 = 10.0;
    const BOTTOM: f64 = 26.0;
    let all = || series.iter().flatten();
    let bounds = |of: fn(&(f64, f64)) -> f64| {
        all()
            .map(of)
            .fold((f64::INFINITY, f64::NEG_INFINITY), |b, v| {
                (b.0.min(v), b.1.max(v))
            })
    };
    let (from, to) = bounds(|p| p.0);
    let (low, high) =
        (marks.iter()).fold(bounds(|p| p.1), |b, m| (b.0.min(m.price), b.1.max(m.price)));
    if to <= from {
        return "<p class=\"soft\">Not enough data to draw.</p>".into();
    }
    let (low, high) = match axis {
        Axis::Percent => (low.min(0.0), high.max(0.0)),
        // Room for the marks.
        Axis::Price => (low - (high - low) * 0.05, high + (high - low) * 0.05),
    };
    let step = nice_step(if high > low { high - low } else { 1.0 });
    let (floor, ceil) = ((low / step).floor(), (high / step).ceil());
    let ceil = if ceil > floor { ceil } else { floor + 1.0 };
    let x = |ts: f64| LEFT + (ts - from) / (to - from) * (W - LEFT - RIGHT);
    let y = |v: f64| TOP + (ceil - v / step) / (ceil - floor) * (H - TOP - BOTTOM);

    let mut out = format!(
        "<div class=\"scroll\"><svg viewBox=\"0 0 {W} {H}\" role=\"img\" aria-label=\"{}\">",
        esc(label)
    );
    let decimals = if step >= 1.0 {
        0
    } else {
        (-step.log10().floor()) as usize
    };
    for n in 0..=((ceil - floor).round() as usize) {
        let k = floor + n as f64;
        let py = y(k * step);
        let class = if k == 0.0 { "zero" } else { "grid" };
        let unit = if axis == Axis::Percent { "%" } else { "" };
        let text = group_thousands(&format!("{:.decimals$}", k * step));
        let _ = write!(
            out,
            "<line class=\"{class}\" x1=\"{LEFT}\" x2=\"{:.0}\" y1=\"{py:.1}\" y2=\"{py:.1}\"/><text x=\"{:.0}\" y=\"{:.1}\" text-anchor=\"end\">{text}{unit}</text>",
            W - RIGHT,
            LEFT - 8.0,
            py + 4.0
        );
    }
    let ticks = time_ticks(from, to);
    let spread = ticks.first().is_some_and(|t| t.0 == from);
    for (i, (ts, text)) in ticks.iter().enumerate() {
        // Labels at the very edges would be cut off if centred.
        let anchor = match i {
            0 if spread => "start",
            _ if spread && i + 1 == ticks.len() => "end",
            _ => "middle",
        };
        let _ = write!(
            out,
            "<text x=\"{:.1}\" y=\"{:.0}\" text-anchor=\"{anchor}\">{text}</text>",
            x(*ts).clamp(LEFT, W - RIGHT),
            H - 6.0
        );
    }
    // The strategy is drawn last, on top.
    for (i, line) in series.iter().enumerate().rev() {
        let _ = write!(out, "<polyline class=\"c c{i}\" points=\"");
        for (ts, v) in line {
            let _ = write!(out, "{:.1},{:.1} ", x(*ts), y(*v));
        }
        out.push_str("\"/>");
    }
    // The tip is at the price: a buy points up to it, a sale down.
    for (buy, class, way) in [(true, "mb", 9), (false, "ms", -9)] {
        let own: Vec<&Mark> = marks.iter().filter(|m| m.buy == buy).collect();
        if own.is_empty() {
            continue;
        }
        let _ = write!(out, "<path class=\"{class}\" d=\"");
        for mark in own {
            let (at, price) = (x(mark.at), y(mark.price));
            let _ = write!(out, "M{at:.1} {price:.1}l5 {way}h-10z");
        }
        out.push_str("\"/>");
    }
    out.push_str("</svg></div>");
    out
}

fn legend(items: &[(String, String)]) -> String {
    let mut out = String::from("<ul class=\"legend\">");
    for (i, (name, value)) in items.iter().enumerate() {
        let _ = write!(
            out,
            "<li><span class=\"key k{i}\"></span>{} <span class=\"soft\">{value}</span></li>",
            esc(name)
        );
    }
    out + "</ul>"
}

/// Percent change of `value` from `start`.
fn growth(start: Decimal, value: Decimal) -> f64 {
    ((value - start) / start * Decimal::ONE_HUNDRED)
        .to_f64()
        .unwrap_or(0.0)
}

/// Return of each line in each calendar year; the first and last year can be partial.
fn years_table(lines: &[Line<'_>], start: Decimal, run: &Run) -> String {
    let mut years: BTreeMap<i32, Vec<Option<f64>>> = BTreeMap::new();
    for (i, line) in lines.iter().enumerate() {
        let mut ends: BTreeMap<i32, Decimal> = BTreeMap::new();
        for (ts, value) in line.curve {
            ends.insert(run.year(*ts), *value);
        }
        let mut before = start;
        for (year, end) in ends {
            let row = years.entry(year).or_insert_with(|| vec![None; lines.len()]);
            row[i] = (before > Decimal::ZERO).then(|| growth(before, end));
            before = end;
        }
    }
    let mut out = String::from("<div class=\"scroll\"><table><tr><th class=\"l\">Year</th>");
    for line in lines {
        let _ = write!(out, "<th>{}</th>", esc(&line.name));
    }
    out.push_str("</tr>");
    for (year, row) in years {
        let _ = write!(out, "<tr><td class=\"l\">{year}</td>");
        for cell in row {
            let _ = write!(out, "<td>{}</td>", cell.map(signed).unwrap_or_default());
        }
        out.push_str("</tr>");
    }
    out + "</table></div>"
}

/// With its sign, so that a gain and a loss differ without any colour.
pub(super) fn with_sign(pct: f64) -> String {
    let text = signed(pct);
    if pct > 0.0 && text != "0.00%" {
        format!("+{text}")
    } else {
        text
    }
}

fn money_with_sign(amount: Decimal, currency: Currency) -> String {
    let text = display_money(amount, currency);
    if amount > Decimal::ZERO && !text.trim_matches(['0', '.']).is_empty() {
        format!("+{text}")
    } else {
        text
    }
}

pub(super) const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

fn months_table(output: &BacktestOutput) -> String {
    let years = &output.breakdown.years;
    let mut out = String::from(
        "<section><h2>Return by month</h2><div class=\"scroll\"><table class=\"months\"><tr><th class=\"l\">Year</th>",
    );
    for name in MONTHS {
        let _ = write!(out, "<th>{name}</th>");
    }
    out.push_str("<th>Year</th></tr>");
    for year in years {
        let _ = write!(out, "<tr><td class=\"l\">{}</td>", year.year);
        for month in (1..).take(MONTHS.len()) {
            let found = year.months.iter().find(|m| m.month == month);
            let text = found.map_or_else(String::new, |m| {
                with_sign(m.return_pct) + if m.whole { "" } else { "*" }
            });
            let _ = write!(out, "<td>{text}</td>");
        }
        let _ = write!(out, "<td><b>{}</b></td></tr>", with_sign(year.return_pct));
    }
    out.push_str("</table></div><p class=\"soft\">Of the strategy, after costs. The months of a year multiply to the year; they do not add up to it.");
    if years.iter().flat_map(|y| &y.months).any(|m| !m.whole) {
        out.push_str(" * The test does not cover every weekday of this month.");
    }
    out + "</p></section>"
}

fn shares_table(output: &BacktestOutput) -> String {
    let currency = output.result.initial_cash.currency;
    let sum = |amount: Decimal| money_with_sign(amount, currency);
    let mut out = String::from(
        "<section><h2>Result by share</h2><div class=\"scroll\"><table><tr><th class=\"l\">Share</th><th>Closed trades</th><th>Result of closed</th><th>Still held</th><th>Result of those</th><th>Part of the return</th></tr>",
    );
    let shares = &output.breakdown.shares;
    for share in shares {
        let held = if share.open_qty.is_zero() {
            [String::new(), String::new()]
        } else {
            let qty = group_thousands(&share.open_qty.normalize().to_string());
            [qty, sum(share.open)]
        };
        let _ = write!(
            out,
            "<tr><td class=\"l\">{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            esc(&report::short(&share.instrument.to_string())),
            share.trades,
            sum(share.closed),
            held[0],
            held[1],
            with_sign(share.return_pct)
        );
    }
    let _ = write!(
        out,
        "<tr><td class=\"l\"><b>Together</b></td><td>{}</td><td>{}</td><td></td><td>{}</td><td>{}</td></tr></table></div>\
         <p class=\"soft\">After charges, in the order of the symbols, so not the best first. What is still held is counted at the last price, without the cost of selling it. Both results together are the change of the account.</p></section>",
        shares.iter().map(|s| s.trades).sum::<usize>(),
        sum(shares.iter().map(|s| s.closed).sum()),
        sum(shares.iter().map(|s| s.open).sum()),
        with_sign(output.result.total_return_pct)
    );
    out
}

fn falls_table(output: &BacktestOutput) -> String {
    let falls = &output.breakdown.falls;
    let mut out = String::from("<section><h2>The deepest falls</h2>");
    if falls.is_empty() {
        return out + "<p>The account was never below an earlier high.</p></section>";
    }
    out.push_str("<div class=\"scroll\"><table><tr><th class=\"l\">First day below the high</th><th class=\"l\">Lowest day</th><th class=\"l\">Back at the high</th><th>Depth</th><th>Days</th></tr>");
    for fall in falls {
        let _ = write!(
            out,
            "<tr><td class=\"l\">{}</td><td class=\"l\">{}</td><td class=\"l\">{}</td><td>{}</td><td>{}</td></tr>",
            fall.from,
            fall.lowest,
            fall.recovered
                .map_or_else(|| "not recovered".into(), |day| day.to_string()),
            signed(-fall.depth_pct),
            fall.days
        );
    }
    out + "</table></div><p class=\"soft\">Days are calendar days, for one that has not recovered up to the end of the test. The account is valued at the end of each bar.</p></section>"
}

fn trades_table(output: &BacktestOutput, run: &Run) -> Result<String> {
    let r = &output.result;
    let currency = r.initial_cash.currency;
    if let Some(why) = &output.assessment.no_trades_reason {
        return Ok(format!("<p>No trades: {}.</p>", esc(why)));
    }
    let mut out = format!(
        "<p>{}. Fees: {}{}. {}</p>",
        esc(&report::trades_text(output)),
        esc(&display_money(r.total_fees, currency)),
        esc(&report::fees_by_model(r).map_or_else(String::new, |each| format!(" ({each})"))),
        if r.short.is_some() {
            "Results are on the purchase and include the fees of both sides, the cost of borrowing and the \
             dividends paid to the lender."
        } else if r.dividend_payments.is_empty() {
            "Sold results include the fees of both sides."
        } else {
            "Sold results include the fees of both sides and the dividends of the shares sold."
        }
    );
    out.push_str("<div class=\"scroll\"><table><tr><th class=\"l\">Date (UTC)</th><th class=\"l\">Symbol</th><th class=\"l\">Side</th><th>Quantity</th><th>Price</th><th>Fee</th><th>Result</th><th class=\"l\">Why</th><th>Furthest up</th><th>Furthest down</th></tr>");
    let results = closed_results(&r.fills, &r.payments(), currency)?;
    // What is known of a sale stands beside its last fill.
    let last: BTreeMap<&str, usize> = (r.fills.iter().enumerate())
        .map(|(n, fill)| (fill.client_order_id.as_str(), n))
        .collect();
    let sales: BTreeMap<usize, &Sale> = (output.breakdown.sales.iter())
        .filter_map(|sale| Some((*last.get(sale.client_order_id.as_str())?, sale)))
        .collect();
    for (n, (fill, realized)) in r.fills.iter().zip(results).take(MAX_ROWS).enumerate() {
        let why = r.reasons.get(&fill.client_order_id);
        let mut why = why.map_or("", |reason| reason.text.as_str());
        let [mut best, mut worst] = [String::new(), String::new()];
        if let Some(sale) = sales.get(&n) {
            why = sale
                .reason
                .as_ref()
                .map_or("", |reason| reason.text.as_str());
            [best, worst] =
                [sale.best_pct, sale.worst_pct].map(|pct| with_sign(pct.to_f64().unwrap_or(0.0)));
        }
        let result = realized
            .map(|r| display_money(r, currency))
            .unwrap_or_default();
        let _ = write!(
            out,
            "<tr><td class=\"l\">{}</td><td class=\"l\">{}</td><td class=\"l\">{}</td><td>{}</td><td>{}</td><td>{}</td><td>{result}</td><td class=\"l\">{}</td><td>{best}</td><td>{worst}</td></tr>",
            run.when(fill.ts_ns),
            esc(&report::short(&fill.instrument.to_string())),
            if fill.side == Side::Buy {
                "Buy"
            } else {
                "Sell"
            },
            group_thousands(&fill.fill_qty.as_decimal().normalize().to_string()),
            price(fill.fill_price.as_decimal(), currency),
            display_money(fill.fee.amount, currency),
            esc(why),
        );
    }
    out.push_str("</table></div><p class=\"soft\">Furthest up and down: how far the closing prices went from the average purchase price while the position was held, before the sale. For a short sale, up is a gain too.</p>");
    if r.fills.len() > MAX_ROWS {
        let _ = write!(
            out,
            "<p class=\"soft\">The first {MAX_ROWS} of {} fills. `--json` lists them all.</p>",
            r.fills.len()
        );
    }
    Ok(out)
}

/// What the reasons for closing a position led to.
fn reasons_table(output: &BacktestOutput) -> String {
    let currency = output.result.initial_cash.currency;
    let b = &output.breakdown;
    let open: Vec<_> = b.shares.iter().filter(|s| !s.open_qty.is_zero()).collect();
    if b.reasons.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "<section><h2>Why positions were closed</h2><div class=\"scroll\"><table><tr><th class=\"l\">Reason</th><th>Sales</th><th>With a gain</th><th>Result after charges</th></tr>",
    );
    for reason in &b.reasons {
        let part = reason.with_gain as f64 / reason.sales as f64 * 100.0;
        let _ = write!(
            out,
            "<tr><td class=\"l\">{}</td><td>{}</td><td>{part:.0}%</td><td>{}</td></tr>",
            reason.kind.map_or("not known", ReasonKind::label),
            reason.sales,
            money_with_sign(reason.result, currency)
        );
    }
    if !open.is_empty() {
        let _ = write!(
            out,
            "<tr><td class=\"l\">still open at the end</td><td>{}</td><td></td><td>{}</td></tr>",
            open.len(),
            money_with_sign(open.iter().map(|s| s.open).sum(), currency)
        );
    }
    out + "</table></div><p class=\"soft\">One order counts once, however many bars it took. When a stop and the exit rule meet on one bar, the stop is named. Few sales say little about a reason."
        + if output.result.short.is_some() {
            " For shares that were sold short, the purchase that closes the position counts here."
        } else {
            ""
        }
        + "</p></section>"
}

/// One chart for each traded share: its closing prices with the buys and sells.
fn price_charts(output: &BacktestOutput, run: &Run) -> String {
    let fills = &output.result.fills;
    // Prices of the second source must not be passed on, and a chart has all of them.
    let second = |id: &InstrumentId| {
        let id = id.to_string();
        output.instead.iter().any(|one| one.symbol == id)
    };
    let (private, traded): (Vec<_>, Vec<_>) = (run.prices.iter())
        .filter(|(id, _)| fills.iter().any(|f| f.instrument == *id))
        .partition(|(id, _)| second(id));
    if traded.is_empty() && private.is_empty() {
        return String::new();
    }
    let mut out = String::from("<section><h2>Buys and sells on the price</h2>");
    if !private.is_empty() {
        let names: Vec<String> = (private.iter())
            .map(|(id, _)| report::short(&id.to_string()))
            .collect();
        let _ = write!(
            out,
            "<p>No chart for {}: the prices are from the second source, whose terms do not allow passing them on.</p>",
            esc(&names.join(", "))
        );
    }
    for (id, prices) in traded.iter().take(MAX_CHARTS) {
        let name = report::short(&id.to_string());
        let own = || fills.iter().filter(|f| f.instrument == *id);
        let left_out = own().count().saturating_sub(MAX_MARKS);
        let marks: Vec<Mark> = own()
            .skip(left_out)
            .map(|fill| Mark {
                at: run.opened(fill.ts_ns) as f64,
                price: fill.fill_price.as_decimal().to_f64().unwrap_or(0.0),
                buy: fill.side == Side::Buy,
            })
            .collect();
        let line = points(
            prices
                .iter()
                .map(|(ts, close)| (*ts, close.to_f64().unwrap_or(0.0))),
        );
        let buys = marks.iter().filter(|m| m.buy).count();
        let mut chart = format!(
            "<ul class=\"legend\"><li><span class=\"key k0\"></span>Closing price</li><li><span class=\"buy\">\u{25b2}</span> Buy <span class=\"soft\">{buys}</span></li><li><span class=\"sell\">\u{25bc}</span> Sell <span class=\"soft\">{}</span></li></ul>",
            marks.len() - buys
        );
        let label = format!(
            "Closing price of {name} with {buys} buys and {} sells",
            marks.len() - buys
        );
        chart += &draw(&label, &[line], &marks, Axis::Price);
        if left_out > 0 {
            let _ = write!(
                chart,
                "<p>The first {left_out} buys and sells are not drawn, only the newest {MAX_MARKS}.</p>"
            );
        }
        if traded.len() == 1 {
            out += &chart;
        } else {
            let _ = write!(
                out,
                "<details><summary>{}</summary>{chart}</details>",
                esc(&name)
            );
        }
    }
    if traded.len() > MAX_CHARTS {
        let names: Vec<String> = (traded[MAX_CHARTS..].iter())
            .map(|(id, _)| report::short(&id.to_string()))
            .collect();
        let _ = write!(
            out,
            "<p>Drawn are the first {MAX_CHARTS} of {} traded shares. Without a chart: {}.</p>",
            traded.len(),
            esc(&names.join(", "))
        );
    }
    if traded.is_empty() {
        return out + "</section>";
    }
    out + "<p class=\"soft\">The tip of a mark is at the price that was paid or got. Prices are those of the test, adjusted for splits. This page contains prices of a data source, so keep it for your own use.</p></section>"
}

fn refused_section(output: &BacktestOutput, run: &Run) -> String {
    let r = &output.result;
    let a = &output.assessment;
    let mut volume = report::volume_notes(output, run);
    let limit = output.loss_limit.as_ref().map(report::loss_limit_text);
    volume.extend(limit.map(|text| format!("Loss limit: {text}")));
    if r.rejected_orders == 0 && r.open_orders.is_empty() && volume.is_empty() {
        return String::new();
    }
    let mut out = String::from("<section><h2>Refused, cut and waiting orders</h2>");
    for note in volume {
        let _ = write!(out, "<p>{}</p>", esc(&note));
    }
    if r.rejected_orders > 0 {
        let _ = write!(
            out,
            "<p>Orders refused, and so not in the result: {}</p><ul>",
            r.rejected_orders
        );
        for refused in &a.refused {
            let hint = refused
                .setting
                .map(report::setting_hint)
                .unwrap_or_default();
            let _ = write!(
                out,
                "<li>{} because {}. {}</li>",
                refused.count,
                esc(&refused.reason),
                esc(&hint.replace('`', ""))
            );
        }
        out.push_str("</ul>");
    }
    if !r.open_orders.is_empty() {
        let _ = write!(
            out,
            "<p>{} not finished when the data ended.</p>",
            r.open_orders.len()
        );
    }
    out + "</section>"
}

fn checks_section(output: &BacktestOutput) -> String {
    let mut out = String::new();
    if let Some(text) = (output.tested_before.as_ref()).and_then(report::tested_text) {
        let _ = write!(out, "<p><b>Tested before:</b> {}</p>", esc(&text));
    }
    if let Some(c) = &output.cpcv {
        let _ = write!(
            out,
            "<p><b>Overfitting (PBO): {:.0}%.</b> {} nearby settings were tried on {} splits of the data. In {:.0}% of the splits, the settings that looked best on one part ranked at or below the median on the rest. Lower is better, but random prices score below 50% almost half of the time, so a low figure alone proves nothing.</p>\
             <p>Median out-of-sample Sharpe: {:.2}. Best settings: {}{}.</p>\
             <div class=\"scroll\"><table><tr><th class=\"l\">Settings</th><th>Return</th><th>Sharpe after warm-up</th><th>Fills</th></tr>",
            c.pbo.pbo * 100.0,
            c.trials.len(),
            c.pbo.n_splits,
            c.pbo.pbo * 100.0,
            c.pbo.median_oos_sharpe,
            esc(&c.best_params),
            c.best_dsr
                .map(|v| format!(", deflated Sharpe {v:.2} (the chance that it is better than the luckiest of these tries without skill)"))
                .unwrap_or_default()
        );
        let note = c
            .note
            .as_ref()
            .map(|note| format!("<p>Note: {}.</p>", esc(note)));
        for t in &c.trials {
            let _ = write!(
                out,
                "<tr><td class=\"l\">{}</td><td>{}</td><td>{:.2}</td><td>{}</td></tr>",
                esc(&t.params),
                signed(t.total_return_pct),
                t.sharpe,
                t.fills
            );
        }
        out.push_str("</table></div>");
        out.push_str(&note.unwrap_or_default());
    }
    if let Some(w) = &output.walk_forward {
        let _ = write!(
            out,
            "<p><b>Walk-forward:</b> {} folds with the same settings. Average return {} on the earlier part of each fold and {} on the later part.</p>",
            w.folds.len(),
            signed(w.avg_is_return_pct),
            signed(w.avg_oos_return_pct)
        );
    }
    if let Some(m) = &output.monte_carlo {
        let _ = write!(
            out,
            "<p><b>Resampling:</b> the period returns drawn again {} times gave {} at the 5th percentile, {} in the middle and {} at the 95th.</p>",
            m.iterations,
            signed(m.return_p5_pct),
            signed(m.return_p50_pct),
            signed(m.return_p95_pct)
        );
    }
    if out.is_empty() {
        out.push_str(
            "<p>No overfitting check was run. <code>--cpcv</code> and <code>--walkforward</code> show how much of a result may be luck.</p>",
        );
    }
    format!("<section><h2>Checking for luck</h2>{out}</section>")
}

/// Where the prices are from, for a reader.
pub(super) fn source(output: &BacktestOutput, run: &Run) -> String {
    if let Some(label) = run.args.query.source_label() {
        return label.into();
    }
    let labels: Vec<&str> = output.source.split(',').map(venue_label).collect();
    labels.join(" and ")
}

fn costs_text(run: &Run) -> String {
    let each = run.config.cost_model.each();
    let each: Vec<String> = each.iter().map(|model| model_text(run, model)).collect();
    each.join("; ")
}

fn model_text(run: &Run, c: &CostModel) -> String {
    let mut parts = Vec::new();
    match (c.brokerage.flat, c.brokerage.pct) {
        (Some(flat), Some(pct)) => {
            parts.push(format!("brokerage {pct}%, at most {flat} an order"));
        }
        (Some(flat), None) => parts.push(format!("brokerage {flat} an order")),
        (None, Some(pct)) => parts.push(format!("fee {pct}%")),
        (None, None) => parts.push("no commission".into()),
    }
    if let Some(least) = c.brokerage.least {
        parts.push(format!(
            "at least {} or {}% of a smaller order",
            least.flat, least.pct
        ));
    }
    for (name, pct) in [
        ("STT on buys", c.stt_buy_pct),
        ("STT on sells", c.stt_sell_pct),
        ("exchange charge", c.exchange_pct),
        ("SEBI fee", c.sebi_pct),
        ("stamp duty on buys", c.stamp_buy_pct),
        ("GST on brokerage and charges", c.gst_pct),
    ] {
        if !pct.is_zero() {
            parts.push(format!("{name} {pct}%"));
        }
    }
    if let Some(new) = c.exchange_change {
        let day = local_date(&run.ids[0], new.from_ns).format("%-d %B %Y");
        parts.push(format!("exchange charge {}% from {day} on", new.pct));
    }
    if !c.dp_per_sell.is_zero() {
        parts.push(format!("depository charge {} a sale", c.dp_per_sell));
        if let Some(small) = c.dp_small_sale {
            parts.push(format!("or {} under {}", small.dp, small.under));
        }
    }
    format!("{}: {}", c.name, parts.join(", "))
}

fn fill_text(timing: FillTiming) -> &'static str {
    match timing {
        FillTiming::SameClose => {
            "Market orders fill at the close of the bar that gave the signal. That price could no longer be traded, so real results would differ. Limits and stops wait for the next bar."
        }
        FillTiming::NextOpen => {
            "Orders decided on a finished bar fill from the next bar on; market orders at its open."
        }
    }
}

fn symbols_text(run: &Run) -> String {
    let symbols = run.symbols().join(", ");
    match &run.args.query.file {
        Some(file) => format!("{symbols} ({})", file.label()),
        None => symbols,
    }
}

fn settings_section(output: &BacktestOutput, run: &Run) -> String {
    let (from, to) = run.period();
    let risk = &run.config.risk_limits;
    let currency = output.result.initial_cash.currency;
    let kill_switch = if risk.kill_switch_armed {
        "; kill switch on"
    } else {
        ""
    };
    let rows = [
        ("Symbols", symbols_text(run)),
        ("Dates", format!("{from} to {to}")),
        (
            "Bars",
            format!(
                "{} {} bars from {}, saved in the local vault{}",
                group_thousands(&output.bars.to_string()),
                run.frame.adjective(),
                source(output, run),
                if output.unofficial_closes.is_empty() {
                    ""
                } else {
                    " except any that has no official close yet (named under Limits of this test)"
                }
            ),
        ),
        (
            "Starting cash",
            format!(
                "{} {} (simulated)",
                display_money(output.result.initial_cash.amount, currency),
                run.currency()
            ),
        ),
        ("Costs", costs_text(run)),
        ("Slippage", report::slippage_text(output, run)),
        ("Fills", fill_text(run.config.fill_timing).into()),
        (
            "Dividends",
            if run.config.dividends.counted {
                "counted"
            } else {
                "not counted"
            }
            .into(),
        ),
        (
            "Limits",
            format!(
                "one order {}, one position {}% of the account, loss in a day {}{kill_switch}",
                display_money(risk.max_order_notional, currency),
                risk.max_position_weight_pct.normalize(),
                display_money(risk.max_daily_loss, currency)
            ),
        ),
        (
            "Short selling",
            report::short_text(output)
                .map_or("off".into(), |text| format!("on, borrowing cost {text}")),
        ),
        ("Version", format!("StockWise {VERSION}")),
    ];
    let mut out = String::from(
        "<section><h2>Settings to repeat this</h2><div class=\"scroll\"><table class=\"wrap\">",
    );
    let calendar = report::calendar_text(&output.result).map(|text| ("Calendar", text));
    for (name, value) in rows.into_iter().chain(calendar) {
        let _ = write!(
            out,
            "<tr><td class=\"l\">{name}</td><td class=\"l\">{}</td></tr>",
            esc(&value)
        );
    }
    let _ = write!(
        out,
        "</table></div><p>Strategy file:</p><pre>{}</pre><p>Command:</p><pre>{}</pre></section>",
        esc(run.strategy_text().trim_end()),
        esc(&run.command())
    );
    out
}

fn limits_section(output: &BacktestOutput, run: &Run) -> String {
    let mut items = vec![if run.args.query.own {
        "Prices are from your own file. StockWise did not compare them with another source.".into()
    } else {
        format!(
            "Prices are free data from {}. They can be wrong, late or incomplete.",
            source(output, run)
        )
    }];
    items.extend(
        output
            .missing_days
            .iter()
            .map(|m| format!("This test has {}.", m.text())),
    );
    items.extend(output.instead.iter().map(|one| one.text() + "."));
    items.extend(output.unofficial_closes.iter().map(|bar| {
        let text = unofficial_text(bar);
        text[..1].to_uppercase() + &text[1..] + "."
    }));
    if let Some(dividends) = &output.assessment.dividends {
        items.push(if dividends.counted {
            "Prices are adjusted for splits, and dividends are added as cash on the ex-date, to the strategy and to buy and hold alike. They are not reinvested and no tax is taken off. In reality the cash comes days or weeks later. Dividends from before a demerger can count a few percent too high. The index name says whether it counts dividends; one that does reinvests them.".into()
        } else if run.args.query.source_label().is_some() {
            "Dividends are left out of the strategy, of buy and hold and of the index alike, so holding is understated the most.".into()
        } else {
            "Prices are adjusted for splits but not for dividends. Dividends are left out of the strategy, of buy and hold and of the index alike, so holding is understated the most.".to_string()
        });
    }
    items.push(
        "Buy and hold buys at the first open with the same cash and costs, in equal parts, and keeps what does not buy a whole share as cash. Coins are bought in fractions.".into(),
    );
    if output.assessment.index.is_some() {
        items.push("The index has no costs. Nobody can buy it directly.".into());
    }
    items.push("Taxes on gains and interest on idle cash are not included. Positions still open are valued at the last price, without the cost of selling.".into());
    items.push("The symbols were chosen knowing the past. Companies that failed are easy to leave out, and that flatters any backtest.".into());
    let mut out = String::from("<section><h2>Limits of this test</h2><ul>");
    for item in items {
        let _ = write!(out, "<li>{}</li>", esc(&item));
    }
    out + "</ul></section>"
}

/// The whole page.
pub(super) fn render(output: &BacktestOutput, run: &Run) -> Result<String> {
    let r = &output.result;
    let a = &output.assessment;
    let currency = r.initial_cash.currency;
    let start = r.initial_cash.amount;
    let (from, to) = run.period();
    let lines = report::lines(output);
    let title = format!("{} on {}", r.strategy, run.symbols().join(", "));

    let mut out = format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n{GENERATOR} {VERSION}\">\n\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\n\
         <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'\">\n\
         <title>Backtest: {0}</title>\n<style>{STYLE}</style>\n</head>\n<body>\n<main>\n\
         <h1>Backtest: {0}</h1>\n<p class=\"soft\">{from} to {to}, simulated with past prices</p>\n\
         <p class=\"verdict\">{1}</p>\n",
        esc(&title),
        esc(&a.verdict)
    );
    let _ = writeln!(
        out,
        "<p>The strategy held something {:.0}% of the time and had {:.1}% of the account invested on average. Buy and hold is invested all the time.</p>",
        a.exposure.time_in_market_pct, a.exposure.avg_cash_used_pct
    );
    if let Some(confidence) = a.timing_confidence {
        let _ = writeln!(out, "<p>Timing: {}.</p>", timing_sentence(confidence));
    }
    if let Some(why) = &a.no_trades_reason {
        let _ = writeln!(out, "<p>There were no trades: {}.</p>", esc(why));
    }
    for warning in a
        .warnings
        .iter()
        .filter(|w| Some(*w) != a.no_trades_reason.as_ref())
    {
        let _ = writeln!(out, "<p>Warning: {}.</p>", esc(warning));
    }

    let ratio = |v: Option<f64>| v.map_or_else(|| "n/a".into(), |v| format!("{v:.2}"));
    let value_label = format!("Final value, {}", run.currency());
    let tiles = [
        ("Return", signed(r.total_return_pct)),
        ("Largest drawdown", signed(r.max_drawdown_pct)),
        (
            value_label.as_str(),
            display_money(r.final_equity, currency),
        ),
        ("Closed trades", r.trades.to_string()),
        (
            "Closed at a profit",
            r.win_rate
                .map_or_else(|| "n/a".into(), |w| format!("{:.0}%", w * 100.0)),
        ),
        ("Sharpe ratio", ratio(r.sharpe)),
    ];
    out.push_str("<div class=\"tiles\">");
    for (name, value) in tiles {
        let _ = write!(
            out,
            "<div class=\"tile\"><span>{name}</span><b>{}</b></div>",
            esc(&value)
        );
    }
    out.push_str("</div>\n");

    out.push_str("<section><h2>Compared with holding</h2><div class=\"scroll\"><table><tr><th class=\"l\"></th><th>Return</th><th>Largest drawdown</th><th>Final value</th></tr>");
    for line in &lines {
        let _ = write!(
            out,
            "<tr><td class=\"l\">{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            esc(&line.name),
            signed(line.return_pct),
            signed(line.drawdown_pct),
            display_money(line.value, currency)
        );
    }
    out.push_str("</table></div>");
    let slippage = report::slippage_text(output, run);
    let _ = write!(out, "<p>Slippage: {}.</p>", esc(&slippage));
    if let Some(dividends) = &a.dividends {
        let _ = write!(out, "<p>Dividends: {}</p>", esc(&dividends.note));
    }
    if let Some(note) = report::not_bought_note(output) {
        let _ = write!(out, "<p class=\"soft\">{}</p>", esc(&note));
    }
    if let Some(note) = &a.index_note {
        // The page is for sharing: leave the error details, which can name local files, out.
        let note = note.split(": ").next().unwrap_or_default();
        let _ = write!(out, "<p class=\"soft\">No index: {}.</p>", esc(note));
    }
    out.push_str("</section>\n");

    let names = |value: fn(&Line<'_>) -> f64| -> Vec<(String, String)> {
        lines
            .iter()
            .map(|l| (l.name.clone(), signed(value(l))))
            .collect()
    };
    let returns: Vec<_> = lines
        .iter()
        .map(|l| {
            let grown = l
                .curve
                .iter()
                .map(|&(ts, v)| (run.opened(ts), growth(start, v)));
            points(grown)
        })
        .collect();
    let falls: Vec<_> = lines
        .iter()
        .map(|l| {
            let falls = drawdowns(start, l.curve);
            points(falls.into_iter().map(|(ts, v)| (run.opened(ts), v)))
        })
        .collect();
    let _ = write!(
        out,
        "<section><h2>Return since the start</h2>{}{}</section>\n\
         <section><h2>Drawdown: how far below the previous high</h2>{}{}</section>\n",
        legend(&names(|l| l.return_pct)),
        chart("Return in percent since the start", &returns),
        legend(&names(|l| -l.drawdown_pct)),
        chart("Percent below the previous high", &falls)
    );
    if run.by_date() {
        let _ = writeln!(
            out,
            "<section><h2>Return by year</h2>{}<p class=\"soft\">The first and last year can be partial.{}</p></section>",
            years_table(&lines, start, run),
            if run.frame == TimeFrame::W1 {
                " A year ends with the last week that closed in it."
            } else {
                ""
            }
        );
    }
    if !output.breakdown.years.is_empty() {
        let _ = writeln!(out, "{}", months_table(output));
    }
    let _ = writeln!(out, "{}", falls_table(output));
    if output.breakdown.shares.len() > 1 {
        let _ = writeln!(out, "{}", shares_table(output));
    }
    let _ = write!(
        out,
        "{}\n{}\n<section><h2>Trades</h2>{}</section>\n{}\n{}\n{}\n{}\n",
        price_charts(output, run),
        reasons_table(output),
        trades_table(output, run)?,
        refused_section(output, run),
        checks_section(output),
        limits_section(output, run),
        settings_section(output, run)
    );
    let _ = write!(
        out,
        "<section><h2>Disclaimer</h2><p><b>{NOT_ADVICE}</b></p><p>{NOT_REGISTERED} {NO_GUARANTEE} {LIMITATIONS}</p>\
         <p class=\"soft\">Made with <a href=\"{HOMEPAGE}\">StockWise</a> {VERSION}. Full text: DISCLAIMER.md in the same place.</p></section>\n\
         </main>\n</body>\n</html>\n"
    );
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disclaimer_matches_the_project_file() {
        let clean = |s: &str| {
            let words: Vec<&str> = s.split_whitespace().collect();
            words.join(" ")
        };
        let file = clean(&include_str!("../../DISCLAIMER.md").replace("**", ""));
        for part in [NOT_ADVICE, NOT_REGISTERED, NO_GUARANTEE, LIMITATIONS] {
            assert!(file.contains(&clean(part)), "{part}");
        }
    }

    #[test]
    fn long_curves_keep_their_extremes_and_end() {
        let curve = (0..10_000_i64).map(|i| (i, if i == 5_003 { -50.0 } else { (i % 3) as f64 }));
        let thin = points(curve);
        assert!(thin.len() <= MAX_POINTS + 1);
        assert!(thin.contains(&(5_003.0, -50.0)));
        assert_eq!(thin.last().unwrap().0, 9_999.0);
        assert!(thin.windows(2).all(|w| w[0].0 < w[1].0));
        // Several symbols at one time are one point, the last.
        let same = points([(1, 1.0), (1, 2.0), (2, 3.0)].into_iter());
        assert_eq!(same, [(1.0, 2.0), (2.0, 3.0)]);
    }

    #[test]
    fn axis_steps_are_round() {
        for (span, step) in [(4.9, 1.0), (7.0, 2.0), (130.0, 50.0), (0.04, 0.01)] {
            assert!((nice_step(span) - step).abs() < 1e-9, "{span}");
        }
        let year = |y| day_ns(NaiveDate::from_ymd_opt(y, 6, 1).unwrap()).unwrap();
        let labels: Vec<String> = time_ticks(year(2021), year(2024))
            .into_iter()
            .map(|t| t.1)
            .collect();
        assert_eq!(labels, ["2022", "2023", "2024"]);
    }

    #[test]
    fn small_prices_keep_their_digits() {
        assert_eq!(signed(-0.0), "0.00%");
        assert_eq!(signed(-1234.5), "-1,234.50%");
        use rust_decimal_macros::dec;
        assert_eq!(price(dec!(0.000012345), Currency::USDT), "0.00001234");
        assert_eq!(price(dec!(1234.567), Currency::USD), "1,234.57");
    }
}
