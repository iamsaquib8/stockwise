//! What the holdings are worth and what they did today: `watch --portfolio`, and the figures
//! behind `statusbar --portfolio`.
//!
//! Two currencies are only ever added through a current rate. A holding that cannot be
//! priced or converted is named and left out, never counted as zero.
//!
//! Today's change is `quantity * (last - previous close)`, so shares bought today are counted
//! from yesterday's close. In the converted total both days use the current rate: moves in the
//! exchange rate are not part of today's change.

use super::config::WorkspaceConfig;
use super::quotes::{prices_note, utc_time};
use super::statusbar::{self, Row};
use crate::cli::error::bail_invalid;
use crate::cli::{OutputFormat, broker, csv_escape};
use anyhow::Result;
use chrono::TimeZone;
use rust_decimal::{Decimal, RoundingStrategy};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use stockwise_engine::insights::{parts_of_whole, share_text};
use stockwise_types::{Currency, FxRates, InstrumentId, Lot, Money, Position, Price, fmt_age};
use stockwise_venues::{KeylessRouter, route_venue};

const NS_PER_SEC: i64 = 1_000_000_000;
/// A price the feed stopped answering for longer than this is not added to a total.
pub(super) const MAX_SILENCE_SECS: i64 = 5 * 60;

/// In `left_out` for a holding whose value is in the total but whose change is not.
pub(super) const NO_PREV: &str = "no previous close, not in today's change";

/// In `left_out` for a lot that was typed as the exchange quotes the share.
const COST_IN_PENCE: &str = "its unit_cost looks like pence or cents; write it in the main currency, such as 1.25 for 125 pence";

/// Whether what `position` cost was typed in pence, while its price is in pounds.
pub(super) fn cost_looks_small(
    position: &Position,
    id: &InstrumentId,
    mark: Option<Price>,
) -> bool {
    let cost = position.checked_avg_unit_cost().ok().flatten();
    let typed = id.unit().zip(cost).zip(mark);
    typed.is_some_and(|((unit, cost), mark)| unit.looks_small(cost, mark))
}

/// `Left out: X (why)`, or the line for a holding missing from today's change only.
pub(super) fn left_out_line(symbol: &str, why: &str) -> String {
    let symbol: String = symbol.chars().filter(|c| !c.is_control()).collect();
    if why == NO_PREV {
        format!("Not in today's change: {symbol} (no previous close)")
    } else {
        format!("Left out: {symbol} ({why})")
    }
}

const NO_LOTS: &str =
    "no holdings to add up. Import your broker's file with `stockwise holdings import`,
or add one to stockwise.toml:
[[lots]]
symbol = \"AAPL\"
qty = \"10\"
unit_cost = \"180.00\"";

/// The `[[lots]]` of the configuration, one position for each symbol.
pub(super) fn declared_positions(cfg: &WorkspaceConfig) -> Vec<Position> {
    let mut declared: Vec<Position> = Vec::new();
    for lot in &cfg.lots {
        let position = match declared.iter_mut().find(|p| p.instrument == lot.symbol) {
            Some(position) => position,
            None => {
                declared.push(Position::new(
                    lot.symbol.clone(),
                    lot.symbol.infer_currency(cfg.currency),
                    Decimal::ONE,
                ));
                declared.last_mut().expect("just pushed")
            }
        };
        position.lots.push(Lot {
            qty: lot.qty,
            unit_cost: lot.unit_cost,
            fee: lot.fee,
            opened_ts_ns: 0,
        });
    }
    declared
}

/// One holding, in its own currency.
#[derive(Debug, Default)]
pub(super) struct Holding {
    pub id: String,
    pub symbol: String,
    pub venue: String,
    pub currency: Option<Currency>,
    pub qty: Decimal,
    pub last: Option<Decimal>,
    pub prev: Option<Decimal>,
    pub value: Option<Decimal>,
    pub day: Option<Decimal>,
    pub gain: Option<Decimal>,
    /// How much of [`Report::total`] it is, see [`parts_of_whole`].
    pub pct_of_total: Option<Decimal>,
    pub stale: bool,
    /// Unix seconds of the fetch.
    pub as_of: Option<i64>,
    /// When the market made the price.
    pub price_ts_ns: Option<i64>,
    /// Seconds since then.
    pub age_secs: Option<i64>,
}

/// What some holdings add up to.
#[derive(Debug, Clone, Copy)]
pub(super) struct Sum {
    pub currency: Currency,
    pub value: Decimal,
    pub gain: Decimal,
    /// `None` when no holding in the sum has a previous close.
    pub day: Option<Decimal>,
    /// Value at the previous close of the holdings in `day`.
    day_base: Decimal,
}

impl Sum {
    fn new(currency: Currency) -> Self {
        Self {
            currency,
            value: Decimal::ZERO,
            gain: Decimal::ZERO,
            day: None,
            day_base: Decimal::ZERO,
        }
    }

    fn add(&mut self, value: Decimal, gain: Decimal, day: Option<Decimal>, day_base: Decimal) {
        self.value += value;
        self.gain += gain;
        if let Some(day) = day {
            self.day = Some(self.day.unwrap_or_default() + day);
            self.day_base += day_base;
        }
    }

    /// Unrounded; `None` for a net short book, where a percentage would read backwards.
    pub fn day_pct(&self) -> Option<Decimal> {
        if self.day_base <= Decimal::ZERO {
            return None;
        }
        self.day?
            .checked_div(self.day_base)?
            .checked_mul(Decimal::ONE_HUNDRED)
    }
}

#[derive(Debug)]
pub(super) struct RateUsed {
    pub symbol: String,
    pub rate: Decimal,
    pub source: String,
    pub age_ns: i64,
}

#[derive(Debug)]
pub(super) struct Report {
    pub holdings: Vec<Holding>,
    /// One total for each currency held.
    pub by_currency: Vec<Sum>,
    /// Everything that could be converted, in the configured currency.
    pub total: Option<Sum>,
    pub rates: Vec<RateUsed>,
    /// Symbol and why it is missing from a total.
    pub left_out: Vec<(String, &'static str)>,
    /// Oldest fetch behind a cached price in use that could not be refreshed.
    pub stale_since: Option<i64>,
}

impl Report {
    /// Venue and time of each price.
    fn prices(&self) -> impl Iterator<Item = (&str, i64)> {
        self.holdings
            .iter()
            .filter_map(|h| Some((h.venue.as_str(), h.price_ts_ns?)))
    }

    /// Where the prices are from, each venue once.
    pub(super) fn sources(&self) -> Vec<&str> {
        self.prices()
            .map(|(venue, _)| venue)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// When the market made the oldest price.
    pub(super) fn oldest_price(&self) -> Option<i64> {
        self.prices().map(|(_, ts_ns)| ts_ns).min()
    }

    pub(super) fn prices_note<Tz: TimeZone>(&self, tz: &Tz) -> Option<String>
    where
        Tz::Offset: std::fmt::Display,
    {
        prices_note(self.prices(), tz)
    }
}

fn quote_ids(positions: &[Position], base: Currency) -> Vec<InstrumentId> {
    let mut ids: Vec<InstrumentId> = positions.iter().map(|p| p.instrument.clone()).collect();
    let currencies = ids.iter().flat_map(InstrumentId::possible_currencies);
    let rates = FxRates::needed(currencies, base);
    ids.extend(rates);
    ids
}

/// Add up `positions` from the quotes in `rows`.
pub(super) fn report(positions: &[Position], rows: &[Row], base: Currency, now: i64) -> Report {
    let now_ns = now.saturating_mul(NS_PER_SEC);
    let mut fx = FxRates::default();
    let quotes: BTreeMap<&str, &Row> = rows.iter().map(|r| (r.id.as_str(), r)).collect();
    for row in rows {
        // A share's own quote in here is harmless: only rate symbols are ever looked up.
        if let (Ok(id), Some(last), Some(ts)) = (row.id.parse(), row.last, row.ts_ns) {
            fx.insert(id, last, ts, row.fetched_at.saturating_mul(NS_PER_SEC));
        }
    }

    let mut holdings = Vec::with_capacity(positions.len());
    let mut sums: BTreeMap<Currency, (Sum, Vec<usize>)> = BTreeMap::new();
    let mut left_out = Vec::new();
    let mut stale_since: Option<i64> = None;
    for position in positions.iter().filter(|p| !p.lots.is_empty()) {
        let row = quotes
            .get(position.instrument.to_string().as_str())
            .copied();
        let id = &row
            .and_then(Row::instrument)
            .unwrap_or_else(|| position.instrument.clone());
        let mut h = Holding {
            id: id.to_string(),
            symbol: id.symbol().to_string(),
            venue: row
                .filter(|r| r.last.is_some() && !r.venue.is_empty())
                .map_or_else(|| route_venue(id).to_string(), |r| r.venue.clone()),
            // The listing's own currency: guessing the configured one would add up wrong.
            currency: id.quote_currency().ok(),
            qty: position.net_qty(),
            last: row.and_then(|r| r.last),
            prev: row.and_then(|r| r.prev),
            stale: row.is_some_and(|r| r.stale),
            as_of: row.filter(|r| r.last.is_some()).map(|r| r.fetched_at),
            price_ts_ns: row.filter(|r| r.last.is_some()).and_then(|r| r.ts_ns),
            age_secs: row.and_then(|r| r.age_secs(now)),
            ..Holding::default()
        };
        let mark = h.last.and_then(|p| Price::try_new(p).ok());
        h.value = mark.and_then(|m| position.checked_market_value(m).ok());
        h.gain = mark.and_then(|m| position.checked_unrealized_pnl(m).ok());
        let at_prev = h
            .prev
            .and_then(|p| Price::try_new(p).ok())
            .and_then(|m| position.checked_market_value(m).ok());
        h.day = h.value.zip(at_prev).and_then(|(v, p)| v.checked_sub(p));

        let silent = h.stale && h.as_of.is_some_and(|t| now - t > MAX_SILENCE_SECS);
        match (h.currency, h.value, h.gain) {
            (None, ..) => left_out.push((h.symbol.clone(), "currency unknown")),
            _ if cost_looks_small(position, id, mark) => {
                left_out.push((h.symbol.clone(), COST_IN_PENCE));
            }
            _ if silent => left_out.push((h.symbol.clone(), "price is stale")),
            (Some(currency), Some(value), Some(gain)) => {
                let (sum, members) = sums
                    .entry(currency)
                    .or_insert_with(|| (Sum::new(currency), Vec::new()));
                sum.add(value, gain, h.day, at_prev.unwrap_or_default());
                members.push(holdings.len());
                if h.day.is_none() {
                    left_out.push((h.symbol.clone(), NO_PREV));
                }
                if h.stale {
                    stale_since = stale_since.into_iter().chain(h.as_of).min();
                }
            }
            _ => left_out.push((h.symbol.clone(), "no price")),
        }
        holdings.push(h);
    }

    let mut used = BTreeSet::new();
    let mut total: Option<Sum> = None;
    let mut worth = vec![None; holdings.len()];
    for (currency, (sum, members)) in &sums {
        let mut used_here = BTreeSet::new();
        let mut convert = |amount| fx.convert(amount, *currency, base, now_ns, &mut used_here);
        let converted = (|| {
            let day = match sum.day {
                Some(day) => Some(convert(day)?),
                None => None,
            };
            Some((
                convert(sum.value)?,
                convert(sum.gain)?,
                day,
                convert(sum.day_base)?,
            ))
        })();
        match converted {
            Some((value, gain, day, day_base)) => {
                total
                    .get_or_insert_with(|| Sum::new(base))
                    .add(value, gain, day, day_base);
                for n in members {
                    worth[*n] = holdings[*n].value.and_then(&mut convert);
                }
                used.append(&mut used_here);
            }
            None => left_out.extend(
                members
                    .iter()
                    .map(|n| (holdings[*n].symbol.clone(), "no current exchange rate")),
            ),
        }
    }
    for (holding, pct) in holdings.iter_mut().zip(parts_of_whole(&worth)) {
        holding.pct_of_total = pct;
    }
    // A rate that could not be refreshed makes the converted total as old as it is.
    for id in &used {
        if let Some(row) = quotes.get(id.to_string().as_str()).filter(|r| r.stale) {
            stale_since = stale_since.into_iter().chain(Some(row.fetched_at)).min();
        }
    }
    let rates = used
        .iter()
        .filter_map(|id| {
            let (rate, ts) = fx.quote(id)?;
            Some(RateUsed {
                symbol: id.symbol().to_string(),
                rate,
                source: route_venue(id).to_string(),
                age_ns: now_ns.saturating_sub(ts).max(0),
            })
        })
        .collect();
    Report {
        holdings,
        by_currency: sums.into_values().map(|(sum, _)| sum).collect(),
        total,
        rates,
        left_out,
        stale_since,
    }
}

/// The paper account's open positions and cash.
fn paper_account(cfg: &WorkspaceConfig) -> Result<(Vec<Position>, Vec<Money>)> {
    let (paper, cash) = super::paper::look_at_account(cfg)?;
    let mut positions = paper.positions()?;
    positions.retain(|p| !p.lots.is_empty());
    Ok((positions, cash))
}

/// Take the prices out of `rows` that are in another unit than the paper account booked the share in.
fn drop_changed(cfg: &WorkspaceConfig, rows: &mut [Row]) -> Result<()> {
    let (account, _) = super::paper::look_at_account(cfg)?;
    for row in rows {
        if let Some(id) = row.instrument()
            && let Some(why) = account.currency_conflict(&id)?
        {
            eprintln!("warning: {why}");
            row.last = None;
        }
    }
    Ok(())
}

/// Holdings (declared, or the paper account's; never both) and their report.
pub(super) async fn load_report(
    cfg: &WorkspaceConfig,
    paper: bool,
) -> Result<(Report, Vec<Money>, i64)> {
    let (positions, cash) = if paper {
        paper_account(cfg)?
    } else {
        (declared_positions(cfg), Vec::new())
    };
    if positions.is_empty() && !paper {
        bail_invalid!("{NO_LOTS}");
    }
    let now = chrono::Utc::now().timestamp();
    let ids = quote_ids(&positions, cfg.currency);
    let mut rows = if positions.is_empty() {
        Vec::new()
    } else {
        statusbar::load(
            || broker::router(cfg),
            &ids,
            &statusbar::cache_path(&ids),
            now,
        )
        .await?
    };
    if paper {
        drop_changed(cfg, &mut rows)?;
    }
    let report = report(&positions, &rows, cfg.currency, now);
    Ok((report, cash, now))
}

/// The user's holdings for an AI app, and whether every price could be loaded. The prices are those of the free
/// sources, never of the user's broker, and nothing is saved or printed.
pub(super) async fn for_ai(cfg: &WorkspaceConfig) -> Result<(Report, bool)> {
    let positions = declared_positions(cfg);
    let now = chrono::Utc::now().timestamp();
    let ids = quote_ids(&positions, cfg.currency);
    let (rows, whole) = statusbar::load_now(KeylessRouter::new()?, &ids, now).await;
    Ok((report(&positions, &rows, cfg.currency, now), whole))
}

fn round(v: Decimal, places: u32) -> Decimal {
    v.round_dp_with_strategy(places, RoundingStrategy::MidpointAwayFromZero)
}

pub(super) fn money(v: Option<Decimal>) -> String {
    v.map_or_else(|| "n/a".into(), |v| format!("{:.2}", round(v, 2)))
}

/// Signed, to `places` decimals; what rounds to zero is `+`.
pub(super) fn signed(v: Decimal, places: usize) -> String {
    let v = round(v, places as u32);
    let sign = if v.is_sign_negative() && !v.is_zero() {
        "-"
    } else {
        "+"
    };
    format!("{sign}{:.places$}", v.abs())
}

fn change(day: Option<Decimal>, pct: Option<Decimal>) -> String {
    let Some(day) = day else { return "n/a".into() };
    let pct = pct.map_or_else(String::new, |p| format!(" ({}%)", signed(p, 2)));
    format!("{}{pct}", signed(day, 2))
}

/// `61.0%`, or `n/a`.
pub(super) fn part_text(pct: Option<Decimal>) -> String {
    pct.map_or_else(|| "n/a".into(), |pct| share_text(pct, 1))
}

/// Says which holdings have no percent, and what the others are then percents of.
fn percents_note(report: &Report) -> Option<String> {
    let (with, without): (Vec<&Holding>, Vec<&Holding>) =
        (report.holdings.iter()).partition(|h| h.pct_of_total.is_some());
    if with.is_empty() || without.is_empty() {
        return None;
    }
    let (short, unknown): (Vec<&Holding>, Vec<&Holding>) =
        (without.into_iter()).partition(|h| h.value.is_some_and(|v| v <= Decimal::ZERO));
    let names = |of: &[&Holding]| {
        let names: Vec<&str> = of.iter().map(|h| h.symbol.as_str()).collect();
        let names = names.join(", ");
        names
            .chars()
            .filter(|c| !c.is_control())
            .collect::<String>()
    };
    let mut out = String::from("OF TOTAL is the part of all holdings");
    if !unknown.is_empty() {
        out += &format!(" without {}", names(&unknown));
    }
    if !short.is_empty() {
        out += &format!(". A short position is no part of them: {}", names(&short));
    }
    Some(out)
}

/// Marks a price that could not be refreshed, with its age, or an AMFI NAV with its date and age.
fn stale_text(h: &Holding) -> String {
    #[cfg(feature = "personal")]
    if h.venue == stockwise_venues::AMFI_ID {
        let date = h
            .price_ts_ns
            .and_then(|ns| chrono::Utc.timestamp_opt(ns / NS_PER_SEC, 0).single())
            .map(|dt| dt.format("%Y-%m-%d").to_string());
        let age = h.age_secs.map(|a| fmt_age(a * NS_PER_SEC));
        return match (date, age, h.stale) {
            (Some(d), Some(a), true) => format!("  (NAV {d}, stale, {a} old)"),
            (Some(d), Some(a), false) => format!("  (NAV {d}, {a} old)"),
            (Some(d), None, _) => format!("  (NAV {d})"),
            _ if h.stale => "  (stale)".into(),
            _ => String::new(),
        };
    }
    match h.age_secs {
        Some(age) if h.stale => format!("  (stale, {} old)", fmt_age(age * NS_PER_SEC)),
        _ if h.stale => "  (stale)".into(),
        _ => String::new(),
    }
}

fn table<Tz: TimeZone>(report: &Report, base: Currency, cash: &[Money], tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let mut out = format!(
        "{:<14} {:>12} {:>12} {:>15} {:>8} {:>13} {:>14}  CCY",
        "SYMBOL", "QTY", "LAST", "VALUE", "OF TOTAL", "TODAY", "TOTAL GAIN"
    );
    for h in &report.holdings {
        let symbol: String = h.symbol.chars().filter(|c| !c.is_control()).collect();
        let signed_or_na = |v: Option<Decimal>| v.map_or_else(|| "n/a".into(), |v| signed(v, 2));
        out += &format!(
            "\n{symbol:<14} {:>12} {:>12} {:>15} {:>8} {:>13} {:>14}  {}{}",
            h.qty.normalize().to_string(),
            h.last
                .map_or_else(|| "n/a".into(), |p| p.normalize().to_string()),
            money(h.value),
            part_text(h.pct_of_total),
            signed_or_na(h.day),
            signed_or_na(h.gain),
            h.currency.as_ref().map_or("?", |c| c.code()),
            stale_text(h),
        );
    }
    let line = |label: String, s: &Sum| {
        format!(
            "\n{label}: value {}  today {}  total gain {}",
            money(Some(s.value)),
            change(s.day, s.day_pct()),
            signed(s.gain, 2),
        )
    };
    out.push('\n');
    for sum in &report.by_currency {
        out += &line(format!("Total {}", sum.currency.code()), sum);
    }
    // With one currency that is also the configured one, this would repeat the line above.
    let repeats = matches!(report.by_currency.as_slice(), [one] if one.currency == base);
    if let Some(total) = report.total.as_ref().filter(|_| !repeats) {
        out += &line(format!("All in {}", base.code()), total);
    }
    if let Some(note) = percents_note(report) {
        out += &format!("\n{note}");
    }
    if let Some(note) = report.prices_note(tz) {
        out += &format!("\nPrices: {note}");
    }
    for r in &report.rates {
        out += &format!(
            "\nRate: {} {}, {} old ({})",
            r.symbol,
            r.rate.normalize(),
            fmt_age(r.age_ns),
            r.source
        );
    }
    for (symbol, reason) in &report.left_out {
        out += &format!("\n{}", left_out_line(symbol, reason));
    }
    for c in cash {
        out += &format!("\n{}", cash_line(c));
    }
    out
}

fn cash_line(c: &Money) -> String {
    format!(
        "Paper cash, not in the totals: {} {}",
        money(Some(c.amount)),
        c.currency.code()
    )
}

/// A converted sum has as many digits as the division left; round to the currency's own.
fn minor(v: Decimal, currency: Currency) -> Decimal {
    round(v, currency.minor_scale())
}

pub(super) fn sum_json(s: &Sum) -> Value {
    json!({
        "currency": s.currency.code(),
        "value": minor(s.value, s.currency),
        "day_change": s.day.map(|d| minor(d, s.currency)),
        "day_change_pct": s.day_pct().map(|p| round(p, 2)),
        "total_gain": minor(s.gain, s.currency),
    })
}

pub(super) fn left_out_json(report: &Report) -> Value {
    report
        .left_out
        .iter()
        .map(|(symbol, reason)| json!({"symbol": symbol, "reason": reason}))
        .collect()
}

pub(super) fn report_json(report: &Report, base: Currency, paper: bool, cash: &[Money]) -> Value {
    let holdings: Vec<Value> = report
        .holdings
        .iter()
        .map(|h| {
            json!({
                "symbol": h.id,
                "venue": h.venue,
                "currency": h.currency.as_ref().map(|c| c.code()),
                "quantity": h.qty,
                "last": h.last,
                "prev_close": h.prev,
                "value": h.value,
                "day_change": h.day,
                "total_gain": h.gain,
                "pct_of_total": h.pct_of_total.map(|p| round(p, 2)),
                "stale": h.stale,
                "fetched_at": h.as_of,
                "source": h.venue,
                "time": h.price_ts_ns.map(utc_time),
                "age_seconds": h.age_secs,
            })
        })
        .collect();
    let rates: Vec<Value> = report
        .rates
        .iter()
        .map(|r| {
            json!({
                "symbol": r.symbol,
                "rate": r.rate,
                "source": r.source,
                "age_seconds": r.age_ns / NS_PER_SEC,
            })
        })
        .collect();
    let mut out = json!({
        "currency": base.code(),
        "account": if paper { "paper" } else { "lots" },
        "holdings": holdings,
        "totals": report.by_currency.iter().map(sum_json).collect::<Vec<_>>(),
        "converted": report.total.as_ref().map(sum_json),
        "rates": rates,
        "left_out": left_out_json(report),
    });
    if paper {
        out["cash"] = cash
            .iter()
            .map(|c| json!({"currency": c.currency.code(), "amount": c.amount}))
            .collect();
    }
    out
}

/// One line per holding, then a `total` line per currency and the `converted` one. Last those `held` at the
/// broker, which are in no total.
fn report_csv(report: &Report, held: Option<&broker::Held>) -> String {
    let mut out = String::from(
        "row,symbol,currency,quantity,last,value,day_change,day_change_pct,total_gain,note,source,time,pct_of_total",
    );
    let text = |v: Option<Decimal>| v.map_or_else(String::new, |v| v.to_string());
    let mut push = |cells: [String; 13]| {
        out.push('\n');
        out += &cells.map(|c| csv_escape(&c)).join(",");
    };
    for h in &report.holdings {
        let mut notes: Vec<&str> = report
            .left_out
            .iter()
            .filter(|(symbol, _)| *symbol == h.symbol)
            .map(|(_, reason)| *reason)
            .collect();
        if h.stale {
            notes.push("stale");
        }
        push([
            "holding".into(),
            h.id.clone(),
            h.currency.as_ref().map_or("", |c| c.code()).into(),
            h.qty.to_string(),
            text(h.last),
            text(h.value),
            text(h.day),
            String::new(),
            text(h.gain),
            notes.join("; "),
            h.venue.clone(),
            h.price_ts_ns.map(utc_time).unwrap_or_default(),
            text(h.pct_of_total.map(|p| round(p, 2))),
        ]);
    }
    let rate_note: Vec<String> = report
        .rates
        .iter()
        .map(|r| {
            format!(
                "{} {} from {}, {} old",
                r.symbol,
                r.rate.normalize(),
                r.source,
                fmt_age(r.age_ns)
            )
        })
        .collect();
    let totals = report
        .by_currency
        .iter()
        .map(|s| ("total", s, String::new()));
    let converted = report
        .total
        .iter()
        .map(|s| ("converted", s, rate_note.join("; ")));
    for (row, sum, note) in totals.chain(converted) {
        push([
            row.into(),
            String::new(),
            sum.currency.code().into(),
            String::new(),
            String::new(),
            minor(sum.value, sum.currency).to_string(),
            text(sum.day.map(|d| minor(d, sum.currency))),
            text(sum.day_pct().map(|p| round(p, 2))),
            minor(sum.gain, sum.currency).to_string(),
            note,
            String::new(),
            String::new(),
            String::new(),
        ]);
    }
    let Some(held) = held else { return out };
    let mut row = |symbol: String,
                   numbers: [Option<Decimal>; 4],
                   note: String,
                   price: Option<(String, i64)>,
                   part: Option<Decimal>| {
        let [qty, last, value, day] = numbers.map(text);
        let (source, time) = price.map_or_else(Default::default, |(s, ts_ns)| (s, utc_time(ts_ns)));
        push([
            "broker".into(),
            symbol,
            Currency::INR.code().into(),
            qty,
            last,
            value,
            day,
            String::new(),
            String::new(),
            note,
            source,
            time,
            text(part.map(|p| round(p, 2))),
        ]);
    };
    match &held.shares {
        Ok(shares) => {
            for (s, part) in shares.iter().zip(held.parts()) {
                let numbers = [Some(s.qty), s.last, s.value(), s.day()];
                row(
                    s.id.to_string(),
                    numbers,
                    "from openalgo".into(),
                    s.price.clone(),
                    part,
                );
            }
        }
        Err(why) => row(
            String::new(),
            [None; 4],
            format!("openalgo: {why}"),
            None,
            None,
        ),
    }
    out
}

/// Execute `stockwise watch --portfolio`.
pub(super) async fn run_watch(
    cfg: &WorkspaceConfig,
    paper: bool,
    output: OutputFormat,
) -> Result<()> {
    // What the broker holds is apart from the user's own holdings, so it also shows without any of those.
    let held = match paper {
        true => None,
        false => broker::holdings(cfg, chrono::Utc::now().timestamp()).await,
    };
    if let Some(held) = held.as_ref().filter(|_| cfg.lots.is_empty()) {
        match output {
            OutputFormat::Human => println!("{}", held.table(&chrono::Local)),
            OutputFormat::Json => {
                let none = report(&[], &[], cfg.currency, 0);
                let mut out = report_json(&none, cfg.currency, false, &[]);
                out["broker"] = held.json();
                println!("{}", serde_json::to_string_pretty(&out)?);
            }
            OutputFormat::Csv => println!(
                "{}",
                report_csv(&report(&[], &[], cfg.currency, 0), Some(held))
            ),
        }
        return Ok(());
    }
    let (report, cash, _) = load_report(cfg, paper).await?;
    match output {
        OutputFormat::Human if report.holdings.is_empty() => {
            println!("The paper account holds no positions.");
            for c in &cash {
                println!("{}", cash_line(c));
            }
        }
        OutputFormat::Human => {
            println!("{}", table(&report, cfg.currency, &cash, &chrono::Local));
            if let Some(held) = &held {
                println!("\n{}", held.table(&chrono::Local));
            }
        }
        OutputFormat::Json => {
            let mut out = report_json(&report, cfg.currency, paper, &cash);
            if let Some(held) = &held {
                out["broker"] = held.json();
            }
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        OutputFormat::Csv => println!("{}", report_csv(&report, held.as_ref())),
    }
    Ok(())
}

#[cfg(test)]
#[path = "portfolio_tests.rs"]
pub(super) mod tests;

#[cfg(all(test, feature = "personal"))]
mod amfi_tests {
    use super::*;
    use rust_decimal_macros::dec;
    use stockwise_types::Price;

    #[test]
    fn amfi_holding_shows_daily_nav_day_change_and_date() {
        let id: InstrumentId = "AMFI:120503".parse().unwrap();
        let mut pos = Position::new(id.clone(), Currency::INR, Decimal::ONE);
        pos.lots.push(Lot {
            qty: stockwise_types::Qty::new(dec!(100)),
            unit_cost: Price::try_new(dec!(90)).unwrap(),
            fee: Decimal::ZERO,
            opened_ts_ns: 0,
        });
        let nav_ts = chrono::Utc
            .with_ymd_and_hms(2026, 12, 31, 17, 30, 0)
            .single()
            .unwrap()
            .timestamp();
        let now = nav_ts + 3600 * 5;
        let row = Row {
            id: id.to_string(),
            symbol: "120503".into(),
            venue: stockwise_venues::AMFI_ID.into(),
            last: Some(dec!(105.50)),
            prev: Some(dec!(104.00)),
            ts_ns: Some(nav_ts * NS_PER_SEC),
            fetched_at: now,
            stale: false,
            ..Row::default()
        };
        let rep = report(&[pos], &[row], Currency::INR, now);
        assert_eq!(rep.holdings.len(), 1);
        let h = &rep.holdings[0];
        assert_eq!(h.value, Some(dec!(10550.00)));
        assert_eq!(h.day, Some(dec!(150.00)));
        assert_eq!(h.gain, Some(dec!(1550.00)));
        assert_eq!(h.currency, Some(Currency::INR));

        let rendered = table(&rep, Currency::INR, &[], &chrono::Utc);
        assert!(rendered.contains("NAV 2026-12-31"), "{rendered}");
        assert!(rendered.contains("10550.00"), "{rendered}");
        assert!(rendered.contains("+150.00"), "{rendered}");
    }
}
