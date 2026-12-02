//! `tax uk`, `tax ca` and `tax export uk|ca`: capital gains where identical
//! shares are pooled instead of matched by lot — the UK's share
//! identification rules and Section 104 holding ([`crate::tax_uk`]) and
//! Canada's adjusted cost base with the superficial loss rule
//! ([`crate::tax_ca`]). This module gathers the ledger and prices and
//! prints; `tax export` reads only local files.

use super::holdings::{tax_view, tax_warnings};
use super::portfolio::{ESTIMATED_DATE_HINT, Valuation, portfolio_title, signed_money};
use super::*;
use crate::money::{from_minor, times, to_minor};
use crate::portfolio::{self as pf};
use crate::sellpreview::PooledSale;
use crate::tax::{self, Country};
use crate::tax_pool::{self, Ledger, Trade, qty_shares, qty_units};
use crate::{tax_ca, tax_uk};
use chrono::NaiveDate;
use std::path::Path;

/// One holding in `tax uk|ca`: what selling it today would realize at the
/// pool's cost.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct PooledHoldingRow {
    pub(crate) symbol: String,
    pub(crate) shares: f64,
    /// The Section 104 holding's cost, or the adjusted cost base.
    pub(crate) pool_cost: f64,
    pub(crate) value: f64,
    pub(crate) gain: f64,
    pub(crate) estimated_dates: bool,
}

impl CsvRow for PooledHoldingRow {
    const COLUMNS: &'static [&'static str] = &[
        "symbol",
        "shares",
        "pool_cost",
        "value",
        "gain",
        "estimated_dates",
    ];
}

/// The ledger for `country`, with each symbol's quote currency from `val`
/// (a live quote's, else its exchange's).
fn ledger_of(portfolio: &Portfolio, country: Country, val: &Valuation) -> Ledger {
    tax_pool::trades_for(portfolio, country, |s| val.currency(s))
}

/// The ledger for `country` from local files only (exchange currencies).
fn offline_ledger(portfolio: &Portfolio, country: Country) -> Ledger {
    tax_pool::trades_for(portfolio, country, |s| {
        pf::symbol_currency(s).map(str::to_string)
    })
}

/// Each symbol's pool now and what selling it today at `val`'s price would
/// realize, in minor units; symbols without a price are named.
fn unrealized(
    country: Country,
    portfolio: &Portfolio,
    val: &Valuation,
    ledger: &Ledger,
) -> (Vec<PooledHoldingRow>, Vec<i64>, Vec<String>) {
    let mut rows = Vec::new();
    let mut gains = Vec::new();
    let mut unpriced = Vec::new();
    for s in ledger.symbols.iter().filter(|s| s.held > 0) {
        let (qty, cost) = match country {
            Country::Ca => {
                let p = tax_ca::acb_disposals(&s.trades).pool;
                (p.qty, p.acb)
            }
            _ => {
                let p = tax_uk::match_disposals(&s.trades).pool;
                (p.qty, p.cost)
            }
        };
        let Some(price) = val.price(&s.symbol) else {
            unpriced.push(s.symbol.clone());
            continue;
        };
        let Some(scale) = country.currency_scale(&s.currency) else {
            continue;
        };
        let shares = portfolio.holding(&s.symbol).map_or(0.0, |h| h.shares);
        let value = times(to_minor(shares * price), scale);
        gains.push(value - cost);
        rows.push(PooledHoldingRow {
            symbol: s.symbol.clone(),
            shares: qty_shares(qty),
            pool_cost: from_minor(cost),
            value: from_minor(value),
            gain: from_minor(value - cost),
            estimated_dates: s.estimated_dates,
        });
    }
    (rows, gains, unpriced)
}

/// `stockwise tax uk|ca`: the current tax year's disposals under the
/// country's pooling rules, what selling every holding today would add, and
/// the estimate for both.
pub async fn cmd_tax_pooled(country: Country, market: Market, fmt: Format) -> Result<()> {
    let portfolio = Portfolio::load()?;
    let today = chrono::Local::now().date_naive();
    let (year_start, year_end) = country.tax_year(today);
    let (portfolio, val, pending) = tax_view(&views::LiveSource::new(), &portfolio, market).await?;
    let warnings = tax_warnings(&pending, &val);
    if !fmt.is_table() {
        for w in &warnings {
            eprintln!("  {} {}", "!".yellow(), w);
        }
    }
    let ledger = ledger_of(&portfolio, country, &val);
    let (holdings, extra, unpriced) = unrealized(country, &portfolio, &val, &ledger);
    let cur = Some(country.tax_currency());

    match country {
        Country::Uk => {
            let schedule = tax_uk::schedule(&ledger, year_start)
                .context("UK rates before 2016-17 are not modelled")?;
            let in_year: Vec<(NaiveDate, tax_uk::Disposal)> = tax_uk::outcomes(&ledger)
                .into_iter()
                .flat_map(|(_, o)| o.disposals)
                .filter(|d| d.date >= year_start && d.date <= year_end)
                .map(|d| (d.date, d))
                .collect();
            let refs: Vec<(NaiveDate, &tax_uk::Disposal)> =
                in_year.iter().map(|(d, x)| (*d, x)).collect();
            let extra: Vec<(NaiveDate, i64)> = extra.iter().map(|g| (today, *g)).collect();
            let if_sold = tax_uk::summary(year_start, &refs, &extra)
                .context("UK rates before 2016-17 are not modelled")?;
            match fmt {
                Format::Json => {
                    return output::print_json(&serde_json::json!({
                        "country": schedule.country,
                        "tax_year": schedule.tax_year,
                        "currency": schedule.currency,
                        "method": schedule.method,
                        "sales": schedule.sales,
                        "realized": schedule.summary,
                        "holdings": holdings,
                        "if_sold_today": if_sold,
                        "pools": schedule.pools,
                        "unpriced": unpriced,
                        "other_currency": schedule.other_currency,
                        "notes": schedule.notes,
                        "disclaimer": schedule.disclaimer,
                    }));
                }
                Format::Csv => return output::print_csv(&holdings),
                Format::Table => {}
            }
            print_header(&portfolio_title(&format!(
                "Tax Estimate — {} ({})",
                country.name(),
                schedule.tax_year
            )));
            for w in &warnings {
                println!("  {} {}", "!".yellow(), w);
            }
            print_section(&format!(
                "Realized — disposals {} to {}",
                year_start.format("%d %b %Y"),
                year_end.format("%d %b %Y")
            ));
            if schedule.sales.is_empty() {
                println!(
                    "  {}",
                    "No sales of sterling shares recorded this tax year.".dimmed()
                );
            } else {
                println!(
                    "  {:<12} {:<11} {:>9} {:>12} {:>12} {:>11}  {}",
                    "Symbol".bold(),
                    "Sold".bold(),
                    "Qty".bold(),
                    "Proceeds".bold(),
                    "Costs".bold(),
                    "Gain".bold(),
                    "Matched with".bold()
                );
                for r in &schedule.sales {
                    let matched = r
                        .matches
                        .iter()
                        .map(|m| {
                            let on = m
                                .acquired
                                .as_deref()
                                .map_or(String::new(), |d| format!(" {d}"));
                            format!("{} {}{}", m.quantity, m.rule.label(), on)
                        })
                        .collect::<Vec<_>>()
                        .join(" + ");
                    println!(
                        "  {:<12} {:<11} {:>9} {:>12} {:>12} {:>11}  {}",
                        r.symbol.cyan(),
                        r.date_sold,
                        r.quantity,
                        format_price(r.proceeds, cur),
                        format_price(r.allowable_costs, cur),
                        signed_money(r.gain, cur),
                        matched.dimmed()
                    );
                }
            }
            print_holdings(&holdings, cur, "Section 104 cost");
            print_section(&format!(
                "Estimated tax on gains realized in {}",
                schedule.tax_year
            ));
            print_uk_summary(&schedule.summary, cur);
            if !holdings.is_empty() {
                print_section("If you also sold everything today");
                print_uk_summary(&if_sold, cur);
            }
            print_footer(&schedule.notes, &unpriced, &holdings, &schedule.sales);
        }
        _ => {
            let schedule = tax_ca::schedule(&ledger, year_start);
            let in_year: Vec<tax_ca::Disposal> = tax_ca::outcomes(&ledger)
                .into_iter()
                .flat_map(|(_, o)| o.disposals)
                .filter(|d| d.date >= year_start && d.date <= year_end)
                .collect();
            let refs: Vec<&tax_ca::Disposal> = in_year.iter().collect();
            let if_sold = tax_ca::summary(&refs, &extra);
            match fmt {
                Format::Json => {
                    return output::print_json(&serde_json::json!({
                        "country": schedule.country,
                        "tax_year": schedule.tax_year,
                        "currency": schedule.currency,
                        "method": schedule.method,
                        "sales": schedule.sales,
                        "realized": schedule.summary,
                        "holdings": holdings,
                        "if_sold_today": if_sold,
                        "pools": schedule.pools,
                        "unpriced": unpriced,
                        "other_currency": schedule.other_currency,
                        "notes": schedule.notes,
                        "disclaimer": schedule.disclaimer,
                    }));
                }
                Format::Csv => return output::print_csv(&holdings),
                Format::Table => {}
            }
            print_header(&portfolio_title(&format!(
                "Tax Estimate — {} ({})",
                country.name(),
                schedule.tax_year
            )));
            for w in &warnings {
                println!("  {} {}", "!".yellow(), w);
            }
            print_section(&format!(
                "Realized — dispositions {} to {}",
                year_start.format("%d %b %Y"),
                year_end.format("%d %b %Y")
            ));
            if schedule.sales.is_empty() {
                println!(
                    "  {}",
                    "No sales of Canadian-dollar shares recorded this tax year.".dimmed()
                );
            } else {
                println!(
                    "  {:<12} {:<11} {:>9} {:>12} {:>12} {:>10} {:>11} {:>11}",
                    "Symbol".bold(),
                    "Sold".bold(),
                    "Qty".bold(),
                    "Proceeds".bold(),
                    "ACB".bold(),
                    "Outlays".bold(),
                    "Gain".bold(),
                    "Superficial".bold()
                );
                for r in &schedule.sales {
                    println!(
                        "  {:<12} {:<11} {:>9} {:>12} {:>12} {:>10} {:>11} {:>11}",
                        r.symbol.cyan(),
                        r.date_sold,
                        r.quantity,
                        format_price(r.proceeds, cur),
                        format_price(r.adjusted_cost_base, cur),
                        format_price(r.outlays, cur),
                        signed_money(r.gain, cur),
                        if r.superficial_loss > 0.0 {
                            format_price(r.superficial_loss, cur)
                        } else {
                            String::new()
                        }
                    );
                }
            }
            print_holdings(&holdings, cur, "ACB");
            print_section(&format!(
                "Estimated tax on gains realized in {}",
                schedule.tax_year
            ));
            print_ca_summary(&schedule.summary, cur);
            if !holdings.is_empty() {
                print_section("If you also sold everything today");
                print_ca_summary(&if_sold, cur);
            }
            print_footer(&schedule.notes, &unpriced, &holdings, &[]);
        }
    }
    Ok(())
}

fn print_holdings(rows: &[PooledHoldingRow], cur: Option<&str>, cost_label: &str) {
    if rows.is_empty() {
        return;
    }
    print_section("Unrealized — if you sold everything today");
    println!(
        "  {:<12} {:>10} {:>14} {:>14} {:>12}",
        "Symbol".bold(),
        "Shares".bold(),
        cost_label.bold(),
        "Value".bold(),
        "Gain".bold()
    );
    for h in rows {
        let mut label = h.symbol.clone();
        if h.estimated_dates {
            label.push('*');
        }
        println!(
            "  {:<12} {:>10} {:>14} {:>14} {:>12}",
            label.cyan(),
            h.shares,
            format_price(h.pool_cost, cur),
            format_price(h.value, cur),
            signed_money(h.gain, cur)
        );
    }
}

fn print_uk_summary(s: &tax_uk::UkSummary, cur: Option<&str>) {
    let m = |x: f64| format_price(x, cur);
    print_kv(
        "Gains / losses",
        &format!("{} / {}", m(s.gains), m(s.losses)),
    );
    print_kv(
        "Annual exempt amount used",
        &format!(
            "{} of {}",
            m(s.exempt_amount_used),
            m(s.annual_exempt_amount)
        ),
    );
    print_kv("Taxable gain", &m(s.taxable_gain));
    if s.periods.len() > 1 {
        for p in &s.periods {
            print_kv(
                &format!("  {} to {}", p.from, p.to),
                &format!(
                    "{} taxable ({}% / {}%)",
                    m(p.taxable_gain),
                    p.basic_rate,
                    p.higher_rate
                ),
            );
        }
    }
    let higher = s.periods.last().map_or(24.0, |p| p.higher_rate);
    let basic = s.periods.last().map_or(18.0, |p| p.basic_rate);
    let total = if s.tax_higher_rate > 0.0 {
        m(s.tax_higher_rate).red().bold().to_string()
    } else {
        m(s.tax_higher_rate).green().to_string()
    };
    print_kv(&format!("CGT at the higher rate ({higher}%)"), &total);
    print_kv(
        &format!("  at the basic rate ({basic}%)"),
        &m(s.tax_basic_rate),
    );
    if s.loss_carried_forward > 0.0 {
        print_kv("Loss to carry forward", &m(s.loss_carried_forward));
    }
}

fn print_ca_summary(s: &tax_ca::CaSummary, cur: Option<&str>) {
    let m = |x: f64| format_price(x, cur);
    print_kv(
        "Gains / losses",
        &format!("{} / {}", m(s.gains), m(s.losses)),
    );
    if s.superficial_losses_denied > 0.0 {
        print_kv("Superficial losses denied", &m(s.superficial_losses_denied));
    }
    print_kv("Net gain", &signed_money(s.net_gain, cur));
    print_kv("Taxable capital gain (50%)", &m(s.taxable_capital_gain));
    let total = if s.federal_tax_top_rate > 0.0 {
        m(s.federal_tax_top_rate).red().bold().to_string()
    } else {
        m(s.federal_tax_top_rate).green().to_string()
    };
    print_kv(
        &format!("Federal tax ({}%)", tax::CA_TOP_FEDERAL_RATE),
        &total,
    );
    if s.net_capital_loss > 0.0 {
        print_kv("Net capital loss (50%)", &m(s.net_capital_loss));
    }
}

fn print_footer(
    notes: &[String],
    unpriced: &[String],
    holdings: &[PooledHoldingRow],
    sales: &[tax_uk::UkRow],
) {
    println!();
    if !unpriced.is_empty() {
        println!(
            "  {} No live price for {} — excluded from \"if you sold everything today\".",
            "!".yellow(),
            unpriced.join(", ")
        );
    }
    for n in notes {
        println!("  {} {}", "·".dimmed(), n.dimmed());
    }
    if holdings.iter().any(|h| h.estimated_dates) || sales.iter().any(|s| s.dates_estimated) {
        println!("  {}", ESTIMATED_DATE_HINT.dimmed());
    }
    println!(
        "  {}",
        "ESTIMATE from the trades StockWise recorded. Consult an accountant."
            .dimmed()
            .italic()
    );
    println!();
}

/// `tax export uk|ca`: the SA108 or Schedule 3 worksheet of a tax year's
/// sales (CSV, or JSON with `json`), from local files only.
pub(crate) fn tax_export_pooled(
    country: Country,
    fy: Option<&str>,
    out: Option<&Path>,
    json: bool,
) -> Result<()> {
    let today = chrono::Local::now().date_naive();
    let start = match fy {
        Some(label) => crate::tax_export::parse_tax_year(country, label).with_context(|| {
            format!(
                "Invalid tax year '{}': use {}",
                label,
                if country == Country::Uk {
                    "a tax year such as 2025-26"
                } else {
                    "a year such as 2025"
                }
            )
        })?,
        None => country.tax_year(today).0,
    };
    if start > today {
        bail!("{} has not started yet", country.tax_year_label(start));
    }
    let portfolio = Portfolio::load()?;
    let ledger = offline_ledger(&portfolio, country);
    let (body, tax_year, sales) = match country {
        Country::Uk => {
            let s = tax_uk::schedule(&ledger, start).with_context(|| {
                format!(
                    "{}: UK rates before 2016-17 are not modelled",
                    country.tax_year_label(start)
                )
            })?;
            let body = if json {
                format!("{}\n", serde_json::to_string_pretty(&s)?)
            } else {
                tax_uk::csv(&s)
            };
            (body, s.tax_year.clone(), s.sales.len())
        }
        _ => {
            let s = tax_ca::schedule(&ledger, start);
            let body = if json {
                format!("{}\n", serde_json::to_string_pretty(&s)?)
            } else {
                tax_ca::csv(&s)
            };
            (body, s.tax_year.clone(), s.sales.len())
        }
    };
    let Some(path) = out else {
        print!("{body}");
        return Ok(());
    };
    std::fs::write(path, &body).with_context(|| format!("Cannot write {}", path.display()))?;
    print_header(&portfolio_title(&format!(
        "{} worksheet — {}",
        if country == Country::Uk {
            "SA108 capital gains"
        } else {
            "Schedule 3 capital gains"
        },
        tax_year
    )));
    print_kv("Sales", &sales.to_string());
    println!(
        "\n  {}",
        format!("Wrote {} sale(s) to {}", sales, path.display()).green()
    );
    println!(
        "  {}\n",
        "Estimate — verify with your broker's statements before filing."
            .yellow()
            .italic()
    );
    Ok(())
}

/// For `sell --preview` of a UK or Canadian share: the sale of `qty` of
/// `symbol` at `price` (in `currency`, the quote currency) on `date` under
/// the country's pooling rules, and the tax year's pooled results so far as
/// buckets (all short-term: no holding period). `None` when the currency is
/// not the country's.
pub(crate) fn pooled_sale(
    portfolio: &Portfolio,
    country: Country,
    symbol: &str,
    currency: &str,
    qty: f64,
    price: f64,
    date: NaiveDate,
) -> Option<(PooledSale, tax::Buckets)> {
    let scale = country.currency_scale(currency)?;
    let ledger = tax_pool::trades_for(portfolio, country, |s| {
        if s == symbol {
            Some(currency.to_string())
        } else {
            pf::symbol_currency(s).map(str::to_string)
        }
    });
    let (from, to) = country.tax_year(date);
    let mut realized = tax::Buckets::default();
    let trades = ledger
        .symbols
        .iter()
        .find(|s| s.symbol == symbol)
        .map(|s| s.trades.clone())
        .unwrap_or_default();
    let mut with = trades.clone();
    let proceeds = times(to_minor(qty * price), scale);
    with.push(Trade::sell(date, qty_units(qty), proceeds, 0));
    let sale = match country {
        Country::Uk => {
            for (_, o) in tax_uk::outcomes(&ledger) {
                for d in o
                    .disposals
                    .iter()
                    .filter(|d| d.date >= from && d.date <= to)
                {
                    realized.add(from_minor(d.gain()), false);
                }
            }
            let on = |o: &tax_uk::Outcome| {
                o.disposals
                    .iter()
                    .find(|d| d.date == date)
                    .map_or((0, 0), |d| (d.proceeds, d.gain()))
            };
            let (p0, g0) = on(&tax_uk::match_disposals(&trades));
            let (p1, g1) = on(&tax_uk::match_disposals(&with));
            let gain = g1 - g0;
            let proceeds = p1 - p0;
            PooledSale {
                method: "same day, 30 days, Section 104 holding",
                proceeds: from_minor(proceeds),
                cost: from_minor(proceeds - gain),
                gain: from_minor(gain),
                superficial_loss: 0.0,
            }
        }
        _ => {
            for (_, o) in tax_ca::outcomes(&ledger) {
                for d in o
                    .disposals
                    .iter()
                    .filter(|d| d.date >= from && d.date <= to)
                {
                    realized.add(from_minor(d.gain()), false);
                }
            }
            let on = |o: &tax_ca::Outcome| {
                o.disposals
                    .iter()
                    .find(|d| d.date == date)
                    .map_or((0, 0, 0), |d| {
                        (d.proceeds, d.gain(), d.superficial.map_or(0, |s| s.denied))
                    })
            };
            let (p0, g0, s0) = on(&tax_ca::acb_disposals(&trades));
            let (p1, g1, s1) = on(&tax_ca::acb_disposals(&with));
            let gain = g1 - g0;
            let proceeds = p1 - p0;
            let denied = s1 - s0;
            PooledSale {
                method: "adjusted cost base",
                proceeds: from_minor(proceeds),
                cost: from_minor(proceeds - (gain - denied)),
                gain: from_minor(gain),
                superficial_loss: from_minor(denied),
            }
        }
    };
    Some((sale, realized))
}
