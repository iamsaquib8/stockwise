//! `stockwise holdings income`: trailing 12-month passive income, yield-on-cost, current yield,
//! monthly payout breakdown, and upcoming ex-dividend calendar, separated by currency.
//!
//! All cash amounts, cost bases, and payouts use `rust_decimal::Decimal`. Only yield ratios use
//! `f64`. Supports CSV and TOML distribution overrides for Indian REIT/InvIT payouts (dividend,
//! interest, and capital return), and falls back to OpenAlgo when configured and Yahoo `.NS`
//! quotes are stale.

use super::{Broker, Snapshot, folder as holdings_folder, load as load_snapshot};
use crate::cli::config::{ConfigLot, WorkspaceConfig};
use crate::cli::error::bail_invalid;
use crate::cli::{OutputFormat, csv_escape};
use anyhow::{Context, Result};
use chrono::{DateTime, Duration as ChronoDuration, NaiveDate, Utc};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::str::FromStr;
use stockwise_engine::benchmark::display_money;
use stockwise_types::{Currency, Dividend, InstrumentId};
use stockwise_venues::{BrokerQuotes, KeylessRouter, MarketFeed};

/// Default file names auto-loaded from the holdings folder when `--overrides` is omitted.
const DEFAULT_OVERRIDE_FILES: &[&str] = &["distributions.toml", "distributions.csv"];

/// One distribution override entry (e.g. an Indian REIT/InvIT payout split into components).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DistributionOverride {
    pub symbol: String,
    pub ex_date: NaiveDate,
    #[serde(default)]
    pub dividend: Decimal,
    #[serde(default)]
    pub interest: Decimal,
    #[serde(default)]
    pub capital_return: Decimal,
    #[serde(default)]
    pub currency: Option<String>,
}

impl DistributionOverride {
    /// Total cash distribution per unit (`dividend + interest + capital_return`).
    #[cfg_attr(not(test), expect(dead_code))]
    #[must_use]
    pub fn total_per_unit(&self) -> Decimal {
        self.dividend + self.interest + self.capital_return
    }
}

#[derive(Debug, Deserialize)]
struct OverrideFile {
    #[serde(default)]
    distributions: Vec<DistributionOverride>,
}

/// One held position aggregated across imported snapshots and typed `[[lots]]`.
#[derive(Debug, Clone)]
pub(super) struct LotPosition {
    pub symbol: String,
    pub instrument: InstrumentId,
    pub currency: Currency,
    pub qty: Decimal,
    pub cost_basis: Decimal,
}

/// One dividend/distribution event normalized to a date and component breakdown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PayoutEvent {
    pub symbol: String,
    pub ex_date: NaiveDate,
    pub dividend: Decimal,
    pub interest: Decimal,
    pub capital_return: Decimal,
    pub source: &'static str,
}

impl PayoutEvent {
    pub(super) fn total_per_unit(&self) -> Decimal {
        self.dividend + self.interest + self.capital_return
    }
}

/// Income metrics for a single holding.
#[derive(Debug, Clone, Serialize)]
pub struct HoldingIncome {
    pub symbol: String,
    pub qty: Decimal,
    pub cost_basis: Decimal,
    pub current_price: Option<Decimal>,
    pub market_value: Option<Decimal>,
    pub ttm_dividend: Decimal,
    pub ttm_interest: Decimal,
    pub ttm_capital_return: Decimal,
    pub ttm_income: Decimal,
    pub yield_on_cost_pct: Option<f64>,
    pub current_yield_pct: Option<f64>,
    pub price_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_ex_date: Option<NaiveDate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_payout: Option<Decimal>,
}

/// One upcoming ex-dividend calendar entry.
#[derive(Debug, Clone, Serialize)]
pub struct UpcomingDividend {
    pub symbol: String,
    pub ex_date: NaiveDate,
    pub currency: String,
    pub qty: Decimal,
    pub amount_per_unit: Decimal,
    pub dividend: Decimal,
    pub interest: Decimal,
    pub capital_return: Decimal,
    pub estimated_payout: Decimal,
    pub source: String,
}

/// Totals for one currency.
#[derive(Debug, Clone, Serialize)]
pub struct CurrencyTotals {
    pub cost_basis: Decimal,
    pub market_value: Option<Decimal>,
    pub ttm_dividend: Decimal,
    pub ttm_interest: Decimal,
    pub ttm_capital_return: Decimal,
    pub ttm_income: Decimal,
    pub yield_on_cost_pct: Option<f64>,
    pub current_yield_pct: Option<f64>,
}

/// Complete income report for one currency.
#[derive(Debug, Clone, Serialize)]
pub struct CurrencyIncome {
    pub currency: String,
    pub holdings: Vec<HoldingIncome>,
    pub totals: CurrencyTotals,
    pub monthly: BTreeMap<String, Decimal>,
    pub upcoming: Vec<UpcomingDividend>,
}

/// Complete `stockwise holdings income` report.
#[derive(Debug, Clone, Serialize)]
pub struct IncomeReport {
    pub as_of: NaiveDate,
    pub ttm_start: NaiveDate,
    pub days_ahead: u32,
    pub currencies: Vec<CurrencyIncome>,
    pub notes: Vec<String>,
}

fn ratio_pct(numerator: Decimal, denominator: Decimal) -> Option<f64> {
    if denominator <= Decimal::ZERO {
        return None;
    }
    numerator
        .checked_div(denominator)?
        .checked_mul(Decimal::ONE_HUNDRED)?
        .to_f64()
}

fn ex_date_of(ex_ns: i64) -> Option<NaiveDate> {
    DateTime::from_timestamp_nanos(ex_ns).date_naive().into()
}

/// Parse a CSV or TOML distribution override file.
pub(super) fn parse_overrides(path: &Path, text: &str) -> Result<Vec<DistributionOverride>> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext == "toml" {
        let parsed: OverrideFile = toml::from_str(text)
            .with_context(|| format!("cannot parse TOML overrides from `{}`", path.display()))?;
        return Ok(parsed.distributions);
    }
    if ext == "csv" {
        return parse_overrides_csv(path, text);
    }
    bail_invalid!(
        "`{}` must be a `.toml` or `.csv` distribution override file",
        path.display()
    )
}

fn parse_overrides_csv(path: &Path, text: &str) -> Result<Vec<DistributionOverride>> {
    let mut lines = text.lines().filter(|l| {
        let t = l.trim();
        !t.is_empty() && !t.starts_with('#')
    });
    let Some(header_line) = lines.next() else {
        return Ok(Vec::new());
    };
    let headers: Vec<String> = header_line
        .split(',')
        .map(|h| h.trim().to_ascii_lowercase())
        .collect();
    let idx = |name: &str| headers.iter().position(|h| h == name);
    let Some(sym_i) = idx("symbol") else {
        bail_invalid!(
            "`{}` CSV is missing required `symbol` column",
            path.display()
        );
    };
    let Some(date_i) = idx("ex_date") else {
        bail_invalid!(
            "`{}` CSV is missing required `ex_date` column",
            path.display()
        );
    };
    let div_i = idx("dividend");
    let int_i = idx("interest");
    let cap_i = idx("capital_return");
    let amt_i = idx("amount");
    let ccy_i = idx("currency");
    let parse_dec = |cols: &[&str], i: Option<usize>, label: &str| -> Result<Decimal> {
        let Some(col) = i.and_then(|pos| cols.get(pos)) else {
            return Ok(Decimal::ZERO);
        };
        let trimmed = col.trim();
        if trimmed.is_empty() {
            return Ok(Decimal::ZERO);
        }
        Decimal::from_str(trimmed).with_context(|| {
            format!(
                "invalid `{label}` value `{trimmed}` in `{}`",
                path.display()
            )
        })
    };
    let mut out = Vec::new();
    for line in lines {
        let cols: Vec<&str> = line.split(',').collect();
        let symbol = cols
            .get(sym_i)
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if symbol.is_empty() {
            continue;
        }
        let raw_date = cols.get(date_i).map(|s| s.trim()).unwrap_or("");
        let ex_date = NaiveDate::parse_from_str(raw_date, "%Y-%m-%d").with_context(|| {
            format!(
                "invalid `ex_date` `{raw_date}` in `{}` (expected YYYY-MM-DD)",
                path.display()
            )
        })?;
        let mut dividend = parse_dec(&cols, div_i, "dividend")?;
        let interest = parse_dec(&cols, int_i, "interest")?;
        let capital_return = parse_dec(&cols, cap_i, "capital_return")?;
        if div_i.is_none() && int_i.is_none() && cap_i.is_none() {
            dividend = parse_dec(&cols, amt_i, "amount")?;
        }
        let currency = ccy_i
            .and_then(|i| cols.get(i))
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        out.push(DistributionOverride {
            symbol,
            ex_date,
            dividend,
            interest,
            capital_return,
            currency,
        });
    }
    Ok(out)
}

fn load_overrides(
    path: Option<&Path>,
    folder: &Path,
) -> Result<(Vec<DistributionOverride>, Vec<String>)> {
    let mut notes = Vec::new();
    if let Some(explicit) = path {
        let text = std::fs::read_to_string(explicit)
            .with_context(|| format!("cannot read `{}`", explicit.display()))?;
        let parsed = parse_overrides(explicit, &text)?;
        notes.push(format!(
            "Loaded {} distribution override(s) from {}",
            parsed.len(),
            explicit.display()
        ));
        return Ok((parsed, notes));
    }
    for name in DEFAULT_OVERRIDE_FILES {
        let candidate = folder.join(name);
        if candidate.exists() {
            let text = std::fs::read_to_string(&candidate)
                .with_context(|| format!("cannot read `{}`", candidate.display()))?;
            let parsed = parse_overrides(&candidate, &text)?;
            notes.push(format!(
                "Loaded {} distribution override(s) from {}",
                parsed.len(),
                candidate.display()
            ));
            return Ok((parsed, notes));
        }
    }
    Ok((Vec::new(), notes))
}

/// Merge imported holdings snapshots and typed `[[lots]]` into positions keyed by canonical symbol.
pub(super) fn aggregate_positions(
    snapshots: &[Snapshot],
    lots: &[ConfigLot],
    fallback_currency: Currency,
) -> Vec<LotPosition> {
    let mut map: BTreeMap<String, LotPosition> = BTreeMap::new();
    let mut add = |symbol: &str, qty: Decimal, avg_price: Decimal| {
        if qty <= Decimal::ZERO {
            return;
        }
        let Ok(id) = symbol.parse::<InstrumentId>() else {
            return;
        };
        let canonical = id.canonical();
        let key = canonical.to_string();
        let currency = canonical.quote_currency().unwrap_or(fallback_currency);
        let basis = qty.checked_mul(avg_price).unwrap_or(Decimal::ZERO);
        map.entry(key.clone())
            .and_modify(|p| {
                p.qty += qty;
                p.cost_basis += basis;
            })
            .or_insert(LotPosition {
                symbol: key,
                instrument: canonical,
                currency,
                qty,
                cost_basis: basis,
            });
    };
    for snap in snapshots {
        for h in &snap.holdings {
            add(&h.symbol, h.quantity, h.average_price);
        }
    }
    for lot in lots {
        add(
            &lot.symbol.to_string(),
            lot.qty.as_decimal(),
            lot.unit_cost.as_decimal(),
        );
    }
    map.into_values().collect()
}

/// Combine feed dividends with user overrides. Overrides replace feed entries on the same
/// `(canonical_symbol, ex_date)`.
pub(super) fn merge_payouts(
    feed_dividends: &[Dividend],
    overrides: &[DistributionOverride],
) -> BTreeMap<String, Vec<PayoutEvent>> {
    let mut by_key: BTreeMap<(String, NaiveDate), PayoutEvent> = BTreeMap::new();
    for div in feed_dividends {
        let Some(ex_date) = ex_date_of(div.ex_ns) else {
            continue;
        };
        let symbol = div.instrument.canonical().to_string();
        by_key.insert(
            (symbol.clone(), ex_date),
            PayoutEvent {
                symbol,
                ex_date,
                dividend: div.amount,
                interest: Decimal::ZERO,
                capital_return: Decimal::ZERO,
                source: "feed",
            },
        );
    }
    for ov in overrides {
        let symbol = ov
            .symbol
            .parse::<InstrumentId>()
            .map(|id| id.canonical().to_string())
            .unwrap_or_else(|_| ov.symbol.to_ascii_uppercase());
        by_key.insert(
            (symbol.clone(), ov.ex_date),
            PayoutEvent {
                symbol,
                ex_date: ov.ex_date,
                dividend: ov.dividend,
                interest: ov.interest,
                capital_return: ov.capital_return,
                source: "override",
            },
        );
    }
    let mut grouped: BTreeMap<String, Vec<PayoutEvent>> = BTreeMap::new();
    for ((sym, _), event) in by_key {
        grouped.entry(sym).or_default().push(event);
    }
    grouped
}

/// Build an [`IncomeReport`] purely from positions, payouts, and quotes (offline & deterministic).
pub(super) fn build_report(
    positions: &[LotPosition],
    payouts: &BTreeMap<String, Vec<PayoutEvent>>,
    prices: &BTreeMap<String, (Decimal, String, Option<String>)>,
    as_of: NaiveDate,
    days_ahead: u32,
    mut notes: Vec<String>,
) -> IncomeReport {
    let ttm_start = as_of - ChronoDuration::days(365);
    let horizon = as_of + ChronoDuration::days(i64::from(days_ahead));

    let mut by_currency: BTreeMap<String, Vec<(LotPosition, HoldingIncome)>> = BTreeMap::new();
    let mut monthly_by_ccy: BTreeMap<String, BTreeMap<String, Decimal>> = BTreeMap::new();
    let mut upcoming_by_ccy: BTreeMap<String, Vec<UpcomingDividend>> = BTreeMap::new();

    for pos in positions {
        let ccy = pos.currency.code().to_string();
        let canonical = pos.instrument.canonical().to_string();
        let events = payouts
            .get(&canonical)
            .or_else(|| payouts.get(&pos.symbol))
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let mut ttm_dividend = Decimal::ZERO;
        let mut ttm_interest = Decimal::ZERO;
        let mut ttm_capital_return = Decimal::ZERO;
        let mut next_event: Option<&PayoutEvent> = None;

        for ev in events {
            if ev.ex_date > ttm_start && ev.ex_date <= as_of {
                let d_cash = pos.qty * ev.dividend;
                let i_cash = pos.qty * ev.interest;
                let c_cash = pos.qty * ev.capital_return;
                ttm_dividend += d_cash;
                ttm_interest += i_cash;
                ttm_capital_return += c_cash;
                let month_key = ev.ex_date.format("%Y-%m").to_string();
                *monthly_by_ccy
                    .entry(ccy.clone())
                    .or_default()
                    .entry(month_key)
                    .or_insert(Decimal::ZERO) += d_cash + i_cash + c_cash;
            } else if ev.ex_date > as_of && ev.ex_date <= horizon {
                let per_unit = ev.total_per_unit();
                upcoming_by_ccy
                    .entry(ccy.clone())
                    .or_default()
                    .push(UpcomingDividend {
                        symbol: pos.symbol.clone(),
                        ex_date: ev.ex_date,
                        currency: ccy.clone(),
                        qty: pos.qty,
                        amount_per_unit: per_unit,
                        dividend: ev.dividend,
                        interest: ev.interest,
                        capital_return: ev.capital_return,
                        estimated_payout: pos.qty * per_unit,
                        source: ev.source.to_string(),
                    });
                if next_event.is_none_or(|n| ev.ex_date < n.ex_date) {
                    next_event = Some(ev);
                }
            }
        }

        let ttm_income = ttm_dividend + ttm_interest + ttm_capital_return;
        let (current_price, market_value, price_source, price_note) =
            match prices.get(&canonical).or_else(|| prices.get(&pos.symbol)) {
                Some((px, src, note)) => {
                    if let Some(n) = note {
                        notes.push(format!("{}: {n}", pos.symbol));
                    }
                    (
                        Some(*px),
                        Some(pos.qty * *px),
                        Some(src.clone()),
                        note.clone(),
                    )
                }
                None => (None, None, None, None),
            };
        let yield_on_cost_pct = ratio_pct(ttm_income, pos.cost_basis);
        let current_yield_pct = market_value.and_then(|mv| ratio_pct(ttm_income, mv));
        let (next_ex_date, next_payout) = match next_event {
            Some(ev) => (Some(ev.ex_date), Some(pos.qty * ev.total_per_unit())),
            None => (None, None),
        };

        by_currency.entry(ccy).or_default().push((
            pos.clone(),
            HoldingIncome {
                symbol: pos.symbol.clone(),
                qty: pos.qty,
                cost_basis: pos.cost_basis,
                current_price,
                market_value,
                ttm_dividend,
                ttm_interest,
                ttm_capital_return,
                ttm_income,
                yield_on_cost_pct,
                current_yield_pct,
                price_source,
                price_note,
                next_ex_date,
                next_payout,
            },
        ));
    }

    let mut currencies = Vec::new();
    for (ccy, mut rows) in by_currency {
        rows.sort_by(|a, b| a.1.symbol.cmp(&b.1.symbol));
        let total_cost = rows.iter().fold(Decimal::ZERO, |s, r| s + r.1.cost_basis);
        let total_mv = if rows.iter().all(|r| r.1.market_value.is_some()) {
            Some(
                rows.iter()
                    .filter_map(|r| r.1.market_value)
                    .fold(Decimal::ZERO, |s, v| s + v),
            )
        } else {
            let some_sum = rows
                .iter()
                .filter_map(|r| r.1.market_value)
                .fold(Decimal::ZERO, |s, v| s + v);
            (!some_sum.is_zero()).then_some(some_sum)
        };
        let ttm_div = rows.iter().fold(Decimal::ZERO, |s, r| s + r.1.ttm_dividend);
        let ttm_int = rows.iter().fold(Decimal::ZERO, |s, r| s + r.1.ttm_interest);
        let ttm_cap = rows
            .iter()
            .fold(Decimal::ZERO, |s, r| s + r.1.ttm_capital_return);
        let ttm_inc = ttm_div + ttm_int + ttm_cap;
        let mut upcoming = upcoming_by_ccy.remove(&ccy).unwrap_or_default();
        upcoming.sort_by(|a, b| {
            a.ex_date
                .cmp(&b.ex_date)
                .then_with(|| a.symbol.cmp(&b.symbol))
        });
        currencies.push(CurrencyIncome {
            currency: ccy.clone(),
            holdings: rows.into_iter().map(|r| r.1).collect(),
            totals: CurrencyTotals {
                cost_basis: total_cost,
                market_value: total_mv,
                ttm_dividend: ttm_div,
                ttm_interest: ttm_int,
                ttm_capital_return: ttm_cap,
                ttm_income: ttm_inc,
                yield_on_cost_pct: ratio_pct(ttm_inc, total_cost),
                current_yield_pct: total_mv.and_then(|mv| ratio_pct(ttm_inc, mv)),
            },
            monthly: monthly_by_ccy.remove(&ccy).unwrap_or_default(),
            upcoming,
        });
    }

    IncomeReport {
        as_of,
        ttm_start,
        days_ahead,
        currencies,
        notes,
    }
}

fn format_money_opt(value: Option<Decimal>, code: &str) -> String {
    let ccy = Currency::from_str(code).unwrap_or(Currency::USD);
    value.map_or_else(|| "-".to_string(), |v| display_money(v, ccy))
}

fn format_pct(value: Option<f64>) -> String {
    value.map_or_else(|| "-".to_string(), |v| format!("{v:.2}%"))
}

pub(super) fn render_human(report: &IncomeReport) -> String {
    let mut out = format!(
        "Passive Income & Yield ({} to {}, upcoming {}d)\n",
        report.ttm_start, report.as_of, report.days_ahead
    );
    if report.currencies.is_empty() {
        out.push_str(
            "\nNo held positions found. Import holdings or add `[[lots]]` in stockwise.toml.\n",
        );
        return out;
    }
    for group in &report.currencies {
        let ccy = Currency::from_str(&group.currency).unwrap_or(Currency::USD);
        out.push_str(&format!("\n=== {} ===\n", group.currency));
        out.push_str(&format!(
            "  {:<16}{:>8}{:>14}{:>14}{:>13}{:>9}{:>9}  {}\n",
            "SYMBOL", "QTY", "COST BASIS", "VALUE", "TTM INCOME", "YOC", "YIELD", "PRICE SRC"
        ));
        for h in &group.holdings {
            out.push_str(&format!(
                "  {:<16}{:>8}{:>14}{:>14}{:>13}{:>9}{:>9}  {}\n",
                h.symbol,
                h.qty.normalize(),
                display_money(h.cost_basis, ccy),
                format_money_opt(h.market_value, &group.currency),
                display_money(h.ttm_income, ccy),
                format_pct(h.yield_on_cost_pct),
                format_pct(h.current_yield_pct),
                h.price_source.as_deref().unwrap_or("-"),
            ));
        }
        let t = &group.totals;
        out.push_str(&format!(
            "  {:<16}{:>8}{:>14}{:>14}{:>13}{:>9}{:>9}\n",
            "TOTAL",
            "",
            display_money(t.cost_basis, ccy),
            format_money_opt(t.market_value, &group.currency),
            display_money(t.ttm_income, ccy),
            format_pct(t.yield_on_cost_pct),
            format_pct(t.current_yield_pct),
        ));
        if !t.ttm_interest.is_zero() || !t.ttm_capital_return.is_zero() {
            out.push_str(&format!(
                "  Breakdown: dividend {} | interest {} | capital return {}\n",
                display_money(t.ttm_dividend, ccy),
                display_money(t.ttm_interest, ccy),
                display_money(t.ttm_capital_return, ccy),
            ));
        }
        if !group.monthly.is_empty() {
            out.push_str("  Monthly payouts:\n");
            for (month, amount) in &group.monthly {
                out.push_str(&format!("    {month}  {}\n", display_money(*amount, ccy)));
            }
        }
        if !group.upcoming.is_empty() {
            out.push_str("  Upcoming ex-dividend dates:\n");
            for u in &group.upcoming {
                out.push_str(&format!(
                    "    {}  {:<14} {} / unit  est. {}  [{}]\n",
                    u.ex_date,
                    u.symbol,
                    display_money(u.amount_per_unit, ccy),
                    display_money(u.estimated_payout, ccy),
                    u.source
                ));
            }
        }
    }
    if !report.notes.is_empty() {
        out.push('\n');
        for note in &report.notes {
            out.push_str(&format!("note: {note}\n"));
        }
    }
    out
}

pub(super) fn render_csv(report: &IncomeReport) -> String {
    let mut out = String::from(
        "currency,symbol,qty,cost_basis,current_price,market_value,ttm_dividend,ttm_interest,ttm_capital_return,ttm_income,yield_on_cost_pct,current_yield_pct,price_source,next_ex_date,next_payout\n",
    );
    for group in &report.currencies {
        for h in &group.holdings {
            let row = [
                group.currency.clone(),
                h.symbol.clone(),
                h.qty.normalize().to_string(),
                h.cost_basis.to_string(),
                h.current_price.map_or(String::new(), |v| v.to_string()),
                h.market_value.map_or(String::new(), |v| v.to_string()),
                h.ttm_dividend.to_string(),
                h.ttm_interest.to_string(),
                h.ttm_capital_return.to_string(),
                h.ttm_income.to_string(),
                h.yield_on_cost_pct
                    .map_or(String::new(), |v| format!("{v:.4}")),
                h.current_yield_pct
                    .map_or(String::new(), |v| format!("{v:.4}")),
                h.price_source.clone().unwrap_or_default(),
                h.next_ex_date.map_or(String::new(), |d| d.to_string()),
                h.next_payout.map_or(String::new(), |v| v.to_string()),
            ];
            let escaped: Vec<String> = row.iter().map(|s| csv_escape(s)).collect();
            out.push_str(&escaped.join(","));
            out.push('\n');
        }
    }
    out
}

fn openalgo_fallback(cfg: &WorkspaceConfig) -> Option<std::sync::Arc<BrokerQuotes>> {
    let url = cfg.openalgo_url.as_deref()?;
    let pinned = stockwise_venues::openalgo_server_url(url).ok()?;
    let server = crate::cli::openalgo::saved_login(&pinned, &stockwise_venues::OsKeyring)
        .map_err(|e| format!("{e:#}"));
    Some(std::sync::Arc::new(BrokerQuotes::new(server)))
}

/// Execute `stockwise holdings income`.
pub(super) async fn run(
    cfg: &WorkspaceConfig,
    overrides_path: Option<&Path>,
    as_of_arg: Option<&str>,
    days_ahead: u32,
    format: OutputFormat,
) -> Result<()> {
    let as_of = match as_of_arg {
        Some(raw) => NaiveDate::parse_from_str(raw, "%Y-%m-%d")
            .with_context(|| format!("invalid `--as-of` date `{raw}` (expected YYYY-MM-DD)"))?,
        None => Utc::now().date_naive(),
    };
    let folder = holdings_folder()?;
    let mut snapshots = Vec::new();
    for broker in [Broker::Groww, Broker::Zerodha, Broker::Csv] {
        if let Some(snap) = load_snapshot(&folder, broker)? {
            snapshots.push(snap);
        }
    }
    let fallback_ccy = cfg.currency;
    let positions = aggregate_positions(&snapshots, &cfg.lots, fallback_ccy);
    let (overrides, mut notes) = load_overrides(overrides_path, &folder)?;

    let mut feed = KeylessRouter::new()?;
    if let Some(fallback) = openalgo_fallback(cfg) {
        feed = feed.with_broker_fallback(fallback);
    }

    let from_date = as_of - ChronoDuration::days(365);
    let to_date = as_of + ChronoDuration::days(i64::from(days_ahead));
    let from_ns = from_date
        .and_hms_opt(0, 0, 0)
        .and_then(|dt| dt.and_utc().timestamp_nanos_opt())
        .unwrap_or(0);
    let to_ns = to_date
        .and_hms_opt(23, 59, 59)
        .and_then(|dt| dt.and_utc().timestamp_nanos_opt())
        .unwrap_or(i64::MAX);

    let mut feed_dividends = Vec::new();
    let mut prices: BTreeMap<String, (Decimal, String, Option<String>)> = BTreeMap::new();
    for pos in &positions {
        if let Ok((_, divs)) = feed
            .fetch_history_between(&pos.instrument, "1d", from_ns, to_ns)
            .await
        {
            feed_dividends.extend(divs);
        } else {
            notes.push(format!(
                "{}: could not load dividend history from feed",
                pos.symbol
            ));
        }
        match feed.fetch_quote_and_source(&pos.instrument).await {
            Ok(quoted) => {
                prices.insert(
                    pos.symbol.clone(),
                    (quoted.tick.last.as_decimal(), quoted.source, quoted.note),
                );
            }
            Err(err) => {
                notes.push(format!("{}: price unavailable ({err})", pos.symbol));
            }
        }
    }

    let payouts = merge_payouts(&feed_dividends, &overrides);
    let report = build_report(&positions, &payouts, &prices, as_of, days_ahead, notes);

    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        OutputFormat::Csv => {
            print!("{}", render_csv(&report));
            for note in &report.notes {
                eprintln!("note: {note}");
            }
        }
        OutputFormat::Human => print!("{}", render_human(&report)),
    }
    Ok(())
}

#[cfg(test)]
#[path = "income_tests.rs"]
mod tests;
