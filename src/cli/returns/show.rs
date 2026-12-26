//! The report as text and as JSON.

use super::{FUND, FUND_NAME, Report};
use chrono::{Datelike, NaiveDate};
use rust_decimal::{Decimal, RoundingStrategy};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use stockwise_engine::benchmark::display_money;
use stockwise_engine::money_weighted::Yearly;
use stockwise_engine::returns::{Returns, plain_name};
use stockwise_engine::verdict::Verdict;
use stockwise_types::Currency;

const NOT_KNOWN: &str = "not known";

fn money(amount: Decimal) -> String {
    display_money(amount, Currency::INR)
}

/// `1 January 2026`.
pub(in crate::cli) fn long_day(day: NaiveDate) -> String {
    day.format("%-d %B %Y").to_string()
}

/// The yearly return, or why there is none.
pub(in crate::cli) fn yearly(yearly: &Yearly) -> String {
    match yearly {
        Yearly::Rate { rate } => format!("{:.1}%", rate * 100.0),
        Yearly::TooShort { .. } => "none yet".into(),
        Yearly::NoRate => "none fits".into(),
        Yearly::Several { .. } => "not clear".into(),
    }
}

/// Says in a sentence why there is no single yearly number.
pub(in crate::cli) fn yearly_note(who: &str, yearly: &Yearly) -> Option<String> {
    match yearly {
        Yearly::Rate { .. } => None,
        Yearly::TooShort { days } => Some(format!(
            "No yearly return for {who}: money was in on {days} days, less than a year."
        )),
        Yearly::NoRate => Some(format!(
            "No yearly return for {who}: no rate fits these dates and amounts."
        )),
        Yearly::Several { rates } => {
            let rates: Vec<String> = rates.iter().map(|r| format!("{:.1}%", r * 100.0)).collect();
            Some(format!(
                "No single yearly return for {who}: money went in and out in a way that {} all fit.",
                rates.join(" and ")
            ))
        }
    }
}

pub(in crate::cli) fn verdict(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Ahead => "ahead of the index",
        Verdict::Behind => "behind the index",
        Verdict::TooEarly => "too early to tell",
    }
}

/// How far the money of `who` and of `index` is apart, in one sentence.
pub(in crate::cli) fn so_far(
    returns: &Returns,
    who: &str,
    index: &str,
    currency: Currency,
) -> Option<String> {
    let money = |amount| display_money(amount, currency);
    let ahead = returns.profit - returns.index.as_ref()?.profit;
    Some(if money(ahead.abs()) == "0.00" {
        format!("So far {who} made the same as the same money in {index}.")
    } else {
        let how = if ahead > Decimal::ZERO {
            "more"
        } else {
            "less"
        };
        format!(
            "So far {who} made {} {how} than the same money in {index}.",
            money(ahead.abs())
        )
    })
}

/// Dividends by share and calendar year of the ex-date.
fn by_year(returns: &Returns) -> BTreeMap<(String, i32), Decimal> {
    let mut sums = BTreeMap::new();
    for paid in &returns.received {
        let key = (plain_name(&paid.instrument), paid.ex_day.year());
        *sums.entry(key).or_default() += paid.cash;
    }
    sums
}

/// Everything a reader has to know about the numbers, the most important first.
fn notes(report: &Report) -> Vec<String> {
    let mut notes = unsure(report);
    notes.extend(about(report));
    notes
}

/// What is missing or not certain.
pub(in crate::cli) fn unsure(report: &Report) -> Vec<String> {
    let r = &report.returns;
    let mut notes = Vec::new();
    if !r.is_unknown() {
        notes.extend(yearly_note("your shares", &r.yearly));
    }
    if r.charges_estimated > 0 {
        notes.push(format!(
            "The file has no charges for {} of {} trades. They are an estimate from the usual charges for delivery \
             in India, not what your broker took.",
            r.charges_estimated, r.trades
        ));
    }
    if let Some(index) = r.index.as_ref().filter(|i| i.yearly != r.yearly) {
        notes.extend(yearly_note("the index fund", &index.yearly));
    }
    notes.extend(r.notes.iter().cloned());
    notes.extend(report.price_notes.iter().cloned());
    notes
}

/// What the fund is that stands for the index.
pub(in crate::cli) fn fund_note() -> String {
    format!(
        "The index is {FUND_NAME} ({FUND}), a real fund that follows the Nifty 50. It keeps the dividends of its \
         shares, so they and its own costs are in its price. Charges for buying and selling it are not counted."
    )
}

/// How the numbers are made.
pub(in crate::cli) fn about(report: &Report) -> Vec<String> {
    let r = &report.returns;
    let mut notes = Vec::new();
    if let Some(index) = &r.index {
        notes.push(fund_note());
        notes.push(
            "The same rupees go into the fund and out of it on the days of your buys, sales and dividends."
                .into(),
        );
        if let Some(day) = index.ran_out {
            notes.push(format!(
                "On {} you took out more than the fund was worth. What it could not pay counts as its debt from then on, \
                 and moves with its price.",
                long_day(day)
            ));
        }
    }
    if !r.received.is_empty() {
        notes.push(
            "Dividends count on the ex-date, before tax, for the shares held the day before. The money comes later.".into(),
        );
    }
    notes.push(
        "Only trades in your broker's file count. Shares that came or left without a trade are not seen: a gift, a \
         transfer, a buyback, or a new company after a demerger."
            .into(),
    );
    notes.push(
        "Prices, dividends and splits are Yahoo's. This is a record of the past, not advice."
            .into(),
    );
    notes
}

pub(super) fn text(report: &Report) -> String {
    let r = &report.returns;
    let mut out = String::from("What your shares earned");
    if let Some(first) = r.first_day {
        out += &format!(", {} to {}", long_day(first), long_day(r.as_of));
    }
    out += "\nReal money in INR, after charges and before tax\n\n";
    let index = r.index.as_ref();
    let mut row = |label: &str, own: String, fund: Option<String>| {
        let line = format!("{label:<18} {own:>18} {:>18}", fund.unwrap_or_default());
        out += line.trim_end();
        out.push('\n');
    };
    row("", "Your shares".into(), index.map(|_| "Index fund".into()));
    let own = |amount| {
        if r.is_unknown() {
            NOT_KNOWN.to_string()
        } else {
            money(amount)
        }
    };
    let own_yearly = if r.is_unknown() {
        NOT_KNOWN.to_string()
    } else {
        yearly(&r.yearly)
    };
    row("Put in", own(r.paid_in), None);
    row("Sold for", own(r.taken_out), None);
    row("Dividends", own(r.dividends), None);
    row(
        "Worth at the end",
        own(r.value),
        index.map(|i| money(i.value)),
    );
    row("Profit", own(r.profit), index.map(|i| money(i.profit)));
    let fund_yearly = index.map(|i| yearly(&i.yearly));
    row("Yearly return", own_yearly, fund_yearly);
    row("Charges", own(r.charges), None);
    out.push('\n');
    if let Some(so_far) = so_far(r, "your shares", "the index fund", Currency::INR) {
        out += &format!("{so_far}\n");
    }
    out += &format!(
        "Verdict: {}. {}\n",
        verdict(r.verdict.verdict),
        r.verdict.why
    );

    if !r.shares.is_empty() {
        out += &format!(
            "\n{:<16} {:>12} {:>15} {:>15} {:>13} {:>15} {:>15}\n",
            "SHARE", "QUANTITY", "PUT IN", "SOLD FOR", "DIVIDENDS", "WORTH", "PROFIT"
        );
    }
    for s in &r.shares {
        out += &format!(
            "{:<16} {:>12} {:>15} {:>15} {:>13} {:>15} {:>15}\n",
            plain_name(&s.instrument),
            s.qty.normalize().to_string(),
            money(s.paid_in),
            money(s.taken_out),
            money(s.dividends),
            money(s.value),
            money(s.profit),
        );
    }
    let dividends = by_year(r);
    if !dividends.is_empty() {
        out += "\nDividends received, before tax\n";
        for ((share, year), amount) in &dividends {
            out += &format!("{share:<16} {year} {:>15}\n", money(*amount));
        }
    }
    if !r.left_out.is_empty() {
        out += "\nNot in these numbers\n";
        for left in &r.left_out {
            out += &format!("- {}: {}\n", left.share, left.why);
        }
    }
    out += "\nAbout these numbers\n";
    for note in notes(report) {
        out += &format!("- {note}\n");
    }
    out
}

pub(in crate::cli) fn json(report: &Report) -> Value {
    let r = &report.returns;
    let exact = |amount: Decimal| {
        let mut rounded = amount.round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero);
        rounded.rescale(2);
        rounded.to_string()
    };
    let dividends: Vec<Value> = by_year(r)
        .into_iter()
        .map(|((symbol, year), amount)| json!({"symbol": symbol, "year": year, "amount": exact(amount)}))
        .collect();
    let shares: Vec<Value> = r
        .shares
        .iter()
        .map(|s| {
            json!({
                "symbol": plain_name(&s.instrument),
                "quantity": s.qty.normalize(),
                "paid_in": exact(s.paid_in),
                "sold_for": exact(s.taken_out),
                "dividends": exact(s.dividends),
                "value": exact(s.value),
                "profit": exact(s.profit),
            })
        })
        .collect();
    let own = |amount| (!r.is_unknown()).then(|| exact(amount));
    json!({
        "money": "real",
        "currency": "INR",
        "from": r.first_day,
        "to": r.as_of,
        "priced_on": r.priced_on,
        "paid_in": own(r.paid_in),
        "sold_for": own(r.taken_out),
        "dividends_received": own(r.dividends),
        "value": own(r.value),
        "profit": own(r.profit),
        "yearly": r.yearly,
        "charges": {
            "total": exact(r.charges),
            "trades": r.trades,
            "estimated_trades": r.charges_estimated,
        },
        "index": r.index.as_ref().map(|i| json!({
            "symbol": FUND,
            "name": FUND_NAME,
            "dividends": "kept in the fund and in its price",
            "value": exact(i.value),
            "profit": exact(i.profit),
            "yearly": i.yearly,
            "ran_out": i.ran_out,
        })),
        "verdict": r.verdict,
        "months_compared": r.months.len(),
        "dividends": dividends,
        "shares": shares,
        "left_out": r.left_out,
        "notes": notes(report),
    })
}
