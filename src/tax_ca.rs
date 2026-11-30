//! Canadian capital gains on shares: the adjusted cost base (ACB) of
//! identical properties and the superficial loss rule.
//!
//! **ACB** (Income Tax Act s. 47; CRA guide T4037, "Identical properties"):
//! identical shares share one average cost. A purchase adds its cost and
//! purchase charges to the pool; a sale takes `ACB × shares sold / shares
//! held` out of it. The gain is proceeds less outlays and expenses less the
//! ACB of the shares sold.
//!
//! **Superficial loss** (s. 54 "superficial loss", s. 40(2)(g)(i),
//! s. 53(1)(f)): a loss is denied when the same shares are bought in the 61
//! days from 30 days before to 30 days after the sale and are still held 30
//! days after it. CRA prorates a partial repurchase: denied = least of (S,
//! P, B) / S × loss, where S is the shares sold, P the shares bought in the
//! 61 days and B the shares held at the end of the 30th day after (all
//! identical shares, also those bought before the period). The denied loss
//! is added to the ACB of the substituted shares: to the pool, on the day
//! the last of the substituted shares counted was bought (the sale day when
//! they were already held).
//!
//! Trade dates are used; the CRA counts the 61 days from settlement dates,
//! which can shift the window by a day. Purchases by an affiliated person
//! (a spouse, a company you control) and in a TFSA or RRSP also count;
//! StockWise sees only this portfolio.
//!
//! **Inclusion rate**: one half of a net capital gain is taxable (s. 38).
//! The increase to two thirds announced in Budget 2024 was deferred to 2026
//! and cancelled on 21 March 2025, so one half applies to every year.

use crate::money::from_minor;
use crate::tax_pool::{Side, SymbolTrades, Trade, apportion, qty_shares};
use chrono::{Days, NaiveDate};
use serde::Serialize;

/// Days before and after a sale in which a purchase makes a loss superficial.
pub const SUPERFICIAL_DAYS: u64 = 30;

/// A denied (superficial) loss.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Superficial {
    /// S: shares sold (millionths).
    pub sold: i64,
    /// P: shares bought in the 61 days around the sale.
    pub bought: i64,
    /// B: shares held at the end of the 30th day after the sale.
    pub held_after: i64,
    /// The loss denied, cents (positive).
    pub denied: i64,
    /// The day it was added to the adjusted cost base.
    pub added_on: NaiveDate,
}

/// One day's sale of one security. Money in cents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disposal {
    pub date: NaiveDate,
    pub qty: i64,
    /// Proceeds of disposition (gross).
    pub proceeds: i64,
    /// Outlays and expenses (the sale's charges).
    pub outlays: i64,
    /// ACB of the shares sold.
    pub acb: i64,
    /// Shares sold beyond what the records hold (costed at nil).
    pub unmatched: i64,
    pub superficial: Option<Superficial>,
}

impl Disposal {
    /// Gain or loss before the superficial loss rule.
    pub fn raw_gain(&self) -> i64 {
        self.proceeds - self.outlays - self.acb
    }

    /// Gain or loss as reported: a superficial loss is not deductible.
    pub fn gain(&self) -> i64 {
        self.raw_gain() + self.superficial.map_or(0, |s| s.denied)
    }
}

/// Identical shares held and their adjusted cost base.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Pool {
    /// Millionths of a share.
    pub qty: i64,
    /// Cents.
    pub acb: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub disposals: Vec<Disposal>,
    pub pool: Pool,
}

/// One day's trades of one side, summed.
#[derive(Clone, Copy)]
struct Day {
    date: NaiveDate,
    qty: i64,
    amount: i64,
    charges: i64,
}

fn by_day(trades: &[Trade], side: Side) -> Vec<Day> {
    let mut days: Vec<Day> = Vec::new();
    let mut sorted: Vec<&Trade> = trades.iter().filter(|t| t.side == side).collect();
    sorted.sort_by_key(|t| t.date);
    for t in sorted {
        match days.last_mut() {
            Some(d) if d.date == t.date => {
                d.qty += t.qty;
                d.amount += t.amount;
                d.charges += t.charges;
            }
            _ => days.push(Day {
                date: t.date,
                qty: t.qty,
                amount: t.amount,
                charges: t.charges,
            }),
        }
    }
    days
}

/// Run the ACB of one security over `trades` (any order). On one day,
/// purchases come before sales; a day's sales are one disposition.
pub fn acb_disposals(trades: &[Trade]) -> Outcome {
    let buys = by_day(trades, Side::Buy);
    let sells = by_day(trades, Side::Sell);
    let bought_between = |from: NaiveDate, to: NaiveDate| -> i64 {
        buys.iter()
            .filter(|b| b.date >= from && b.date <= to)
            .map(|b| b.qty)
            .sum()
    };
    // Shares held at the end of `day`.
    let held_at = |day: NaiveDate| -> i64 {
        let b: i64 = buys.iter().filter(|b| b.date <= day).map(|b| b.qty).sum();
        let s: i64 = sells.iter().filter(|s| s.date <= day).map(|s| s.qty).sum();
        (b - s).max(0)
    };

    let mut pool = Pool::default();
    let mut disposals = Vec::new();
    // Denied losses waiting to be added to the ACB: (day, cents).
    let mut pending: Vec<(NaiveDate, i64)> = Vec::new();
    let mut dates: Vec<NaiveDate> = buys.iter().chain(&sells).map(|d| d.date).collect();
    dates.sort();
    dates.dedup();
    let add_due = |pool: &mut Pool, pending: &mut Vec<(NaiveDate, i64)>, day: NaiveDate| {
        pending.retain(|&(on, amount)| {
            if on <= day {
                pool.acb += amount;
                false
            } else {
                true
            }
        });
    };
    for day in dates {
        if let Some(b) = buys.iter().find(|b| b.date == day) {
            pool.qty += b.qty;
            pool.acb += b.amount;
        }
        // Denied losses of earlier sales whose substitutes were bought today.
        add_due(&mut pool, &mut pending, day);
        let Some(s) = sells.iter().find(|s| s.date == day) else {
            continue;
        };
        let q = s.qty.min(pool.qty);
        let acb = if q >= pool.qty {
            pool.acb
        } else {
            apportion(pool.acb, q, pool.qty)
        };
        pool.qty -= q;
        pool.acb -= acb;
        let mut d = Disposal {
            date: day,
            qty: s.qty,
            proceeds: s.amount,
            outlays: s.charges,
            acb,
            unmatched: s.qty - q,
            superficial: None,
        };
        let loss = -d.raw_gain();
        if loss > 0 {
            let start = day - Days::new(SUPERFICIAL_DAYS);
            let end = day + Days::new(SUPERFICIAL_DAYS);
            let p = bought_between(start, end);
            let b = held_at(end);
            let n = s.qty.min(p).min(b);
            if n > 0 {
                let denied = apportion(loss, n, s.qty);
                // Substitutes already held after the sale, then those
                // bought in the 30 days after, earliest first.
                let before = bought_between(start, day).min(held_at(day));
                let added_on = if n <= before {
                    day
                } else {
                    let mut need = n - before;
                    let mut on = end;
                    for x in buys.iter().filter(|x| x.date > day && x.date <= end) {
                        if x.qty >= need {
                            on = x.date;
                            break;
                        }
                        need -= x.qty;
                    }
                    on
                };
                pending.push((added_on, denied));
                d.superficial = Some(Superficial {
                    sold: s.qty,
                    bought: p,
                    held_after: b,
                    denied,
                    added_on,
                });
            }
        }
        disposals.push(d);
        add_due(&mut pool, &mut pending, day);
    }
    // A denial whose substitutes were never bought cannot happen (P and B
    // count them); anything left joins the pool.
    for (_, amount) in pending {
        pool.acb += amount;
    }
    Outcome { disposals, pool }
}

// ── The schedule: `tax ca`, `tax export ca` ──

/// One disposition for Schedule 3, in dollars.
#[derive(Debug, Clone, Serialize)]
pub struct CaRow {
    pub symbol: String,
    pub date_sold: String,
    pub quantity: f64,
    pub proceeds: f64,
    pub adjusted_cost_base: f64,
    pub outlays: f64,
    /// Gain or (loss), after any superficial loss is denied.
    pub gain: f64,
    /// The loss denied by the superficial loss rule (added to the ACB of
    /// the shares bought back).
    pub superficial_loss: f64,
    pub superficial_added_on: Option<String>,
    pub dates_estimated: bool,
}

/// Identical shares held and their ACB after the last trade, in dollars.
#[derive(Debug, Clone, Serialize)]
pub struct CaPoolRow {
    pub symbol: String,
    pub shares: f64,
    pub adjusted_cost_base: f64,
    pub acb_per_share: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CaSummary {
    pub dispositions: usize,
    pub proceeds: f64,
    pub adjusted_cost_base: f64,
    pub outlays: f64,
    pub gains: f64,
    pub losses: f64,
    pub superficial_losses_denied: f64,
    pub net_gain: f64,
    pub inclusion_rate: f64,
    /// Half the net gain (line 12700).
    pub taxable_capital_gain: f64,
    /// Half a net loss, to apply against taxable capital gains of the three
    /// years before or any later year.
    pub net_capital_loss: f64,
    /// At the top federal rate (33%); provincial tax not included.
    pub federal_tax_top_rate: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CaSchedule {
    pub country: &'static str,
    pub tax_year: String,
    pub period_start: String,
    pub period_end: String,
    pub currency: &'static str,
    pub method: &'static str,
    pub disclaimer: &'static str,
    pub sales: Vec<CaRow>,
    pub summary: CaSummary,
    pub pools: Vec<CaPoolRow>,
    pub other_currency: Vec<String>,
    pub notes: Vec<String>,
}

fn r2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

/// The dispositions of each security and its pool now.
pub fn outcomes(ledger: &crate::tax_pool::Ledger) -> Vec<(&SymbolTrades, Outcome)> {
    ledger
        .symbols
        .iter()
        .map(|s| (s, acb_disposals(&s.trades)))
        .collect()
}

/// Totals for a year from its dispositions and, for "if sold today",
/// extra gains (cents).
pub fn summary(rows: &[&Disposal], extra: &[i64]) -> CaSummary {
    let results: Vec<i64> = rows
        .iter()
        .map(|d| d.gain())
        .chain(extra.iter().copied())
        .collect();
    let gains: i64 = results.iter().filter(|g| **g > 0).sum();
    let losses: i64 = -results.iter().filter(|g| **g < 0).sum::<i64>();
    let net = gains - losses;
    let taxable = if net > 0 { apportion(net, 1, 2) } else { 0 };
    let net_loss = if net < 0 { apportion(-net, 1, 2) } else { 0 };
    let tax = apportion(taxable, 3_300, 10_000);
    CaSummary {
        dispositions: results.len(),
        proceeds: from_minor(rows.iter().map(|d| d.proceeds).sum()),
        adjusted_cost_base: from_minor(rows.iter().map(|d| d.acb).sum()),
        outlays: from_minor(rows.iter().map(|d| d.outlays).sum()),
        gains: from_minor(gains),
        losses: from_minor(losses),
        superficial_losses_denied: from_minor(
            rows.iter()
                .filter_map(|d| d.superficial.map(|s| s.denied))
                .sum(),
        ),
        net_gain: from_minor(net),
        inclusion_rate: crate::tax::CA_INCLUSION_RATE,
        taxable_capital_gain: from_minor(taxable),
        net_capital_loss: from_minor(net_loss),
        federal_tax_top_rate: from_minor(tax),
    }
}

/// Schedule 3 workings for the calendar year starting `start` from the
/// ledger's trades.
pub fn schedule(ledger: &crate::tax_pool::Ledger, start: NaiveDate) -> CaSchedule {
    let c = crate::tax::Country::Ca;
    let (from, to) = c.tax_year(start);
    let mut rows = Vec::new();
    let mut pools = Vec::new();
    let mut notes = ledger.notes.clone();
    let mut in_year: Vec<Disposal> = Vec::new();
    for (s, out) in outcomes(ledger) {
        for d in out
            .disposals
            .iter()
            .filter(|d| d.date >= from && d.date <= to)
        {
            if d.unmatched > 0 {
                notes.push(format!(
                    "{}: {} of the shares sold on {} are not in the records; costed at \
                     nil — check `stockwise portfolio lots {}`",
                    s.symbol,
                    qty_shares(d.unmatched),
                    d.date,
                    s.symbol
                ));
            }
            if let Some(x) = d.superficial {
                notes.push(format!(
                    "{}: ${:.2} of the loss on {} is a superficial loss (S {}, P {}, B {}), \
                     added to the ACB on {}",
                    s.symbol,
                    from_minor(x.denied),
                    d.date,
                    qty_shares(x.sold),
                    qty_shares(x.bought),
                    qty_shares(x.held_after),
                    x.added_on
                ));
            }
            rows.push(CaRow {
                symbol: s.symbol.clone(),
                date_sold: d.date.to_string(),
                quantity: qty_shares(d.qty),
                proceeds: from_minor(d.proceeds),
                adjusted_cost_base: from_minor(d.acb),
                outlays: from_minor(d.outlays),
                gain: from_minor(d.gain()),
                superficial_loss: from_minor(d.superficial.map_or(0, |x| x.denied)),
                superficial_added_on: d.superficial.map(|x| x.added_on.to_string()),
                dates_estimated: s.estimated_dates,
            });
            in_year.push(d.clone());
        }
        if out.pool.qty > 0 {
            pools.push(CaPoolRow {
                symbol: s.symbol.clone(),
                shares: qty_shares(out.pool.qty),
                adjusted_cost_base: from_minor(out.pool.acb),
                acb_per_share: r2(from_minor(out.pool.acb) / qty_shares(out.pool.qty)),
            });
        }
    }
    rows.sort_by(|a, b| (&a.date_sold, &a.symbol).cmp(&(&b.date_sold, &b.symbol)));
    let refs: Vec<&Disposal> = in_year.iter().collect();
    let summary = summary(&refs, &[]);
    notes.extend(standard_notes());
    if rows.iter().any(|r| r.dates_estimated) {
        notes.push(
            "Some purchase dates are estimated: the superficial loss rule depends on them. \
             Fix them with `stockwise portfolio lots SYMBOL --lot N --date YYYY-MM-DD`"
                .into(),
        );
    }
    if !ledger.other_currency.is_empty() {
        notes.push(format!(
            "Not included (not in Canadian dollars): {}. The CRA taxes them in dollars at \
             the exchange rate of each trade, which StockWise does not convert yet",
            ledger.other_currency.join(", ")
        ));
    }
    CaSchedule {
        country: c.name(),
        tax_year: c.tax_year_label(start),
        period_start: from.to_string(),
        period_end: to.to_string(),
        currency: "CAD",
        method: "adjusted cost base (average cost), superficial loss rule",
        disclaimer: crate::tax_export::DISCLAIMER,
        sales: rows,
        summary,
        pools,
        other_currency: ledger.other_currency.clone(),
        notes,
    }
}

/// The rules the estimate assumes, for the notes.
pub fn standard_notes() -> Vec<String> {
    vec![
        "Identical shares at their average cost (adjusted cost base); a loss is \
         superficial, and added to the ACB, when the same shares are bought within 30 \
         days before or after the sale and still held 30 days after (CRA T4037)"
            .to_string(),
        "Half of the net gain is taxable (the two-thirds rate proposed in 2024 was \
         cancelled in March 2025); tax at the top federal rate of 33%, before provincial \
         tax"
        .to_string(),
        "Purchases by your spouse or in your TFSA or RRSP can also make a loss \
         superficial; StockWise sees only this portfolio. Shares in a TFSA or RRSP are \
         not taxable: keep them in another portfolio"
            .to_string(),
    ]
}

/// Schedule 3 worksheet as CSV.
pub fn csv(s: &CaSchedule) -> String {
    let mut out = String::new();
    let mut line = |fields: &[&str]| out.push_str(&crate::output::csv_line(fields));
    line(&[
        "StockWise Schedule 3 (capital gains) worksheet",
        s.disclaimer,
    ]);
    line(&["Tax year", &s.tax_year]);
    line(&["Currency", s.currency]);
    line(&["Cost method", s.method]);
    line(&[]);
    line(&[
        "Symbol",
        "Date sold",
        "Quantity",
        "Proceeds of disposition",
        "Adjusted cost base",
        "Outlays and expenses",
        "Gain or (loss)",
        "Superficial loss denied",
    ]);
    let m = |x: f64| format!("{:.2}", x + 0.0);
    for r in &s.sales {
        line(&[
            &r.symbol,
            &r.date_sold,
            &r.quantity.to_string(),
            &m(r.proceeds),
            &m(r.adjusted_cost_base),
            &m(r.outlays),
            &m(r.gain),
            &if r.superficial_loss > 0.0 {
                m(r.superficial_loss)
            } else {
                String::new()
            },
        ]);
    }
    line(&[]);
    let t = &s.summary;
    line(&["Schedule 3", "Amount (CAD)"]);
    line(&["Dispositions", &t.dispositions.to_string()]);
    for (label, value) in [
        ("Proceeds of disposition", t.proceeds),
        ("Adjusted cost base", t.adjusted_cost_base),
        ("Outlays and expenses", t.outlays),
        ("Gains", t.gains),
        ("Losses (after superficial losses)", t.losses),
        ("Superficial losses denied", t.superficial_losses_denied),
        ("Net gain or (loss)", t.net_gain),
        ("Taxable capital gain (line 12700)", t.taxable_capital_gain),
        ("Net capital loss to carry over", t.net_capital_loss),
        ("Estimated federal tax at 33%", t.federal_tax_top_rate),
    ] {
        line(&[label, &m(value)]);
    }
    if !s.pools.is_empty() {
        line(&[]);
        line(&["Holding", "Shares", "Adjusted cost base", "ACB per share"]);
        for p in &s.pools {
            line(&[
                &p.symbol,
                &p.shares.to_string(),
                &m(p.adjusted_cost_base),
                &m(p.acb_per_share),
            ]);
        }
    }
    if !s.notes.is_empty() {
        line(&[]);
        line(&["Notes"]);
        for n in &s.notes {
            line(&[n]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tax_pool::QTY_SCALE;

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    fn sh(n: i64) -> i64 {
        n * QTY_SCALE
    }

    /// CRA guide T4037 (Capital Gains, 2025), "Identical properties",
    /// Example 1, STU Ltd.: 100 shares at $15 (2001), 150 at $20 (2006):
    /// ACB $4,500 for 250, $18.00 a share. 200 sold in 2008 take $3,600,
    /// leaving $900 for 50. 350 bought at $21 (2025): $8,250 for 400,
    /// $20.63 a share.
    #[test]
    fn t4037_identical_properties_example_1() {
        let trades = [
            Trade::buy(d("2001-03-01"), sh(100), 150_000),
            Trade::buy(d("2006-03-01"), sh(150), 300_000),
            Trade::sell(d("2008-03-01"), sh(200), 500_000, 0),
            Trade::buy(d("2025-03-01"), sh(350), 735_000),
        ];
        let out = acb_disposals(&trades);
        assert_eq!(out.disposals[0].acb, 360_000);
        assert_eq!(out.disposals[0].gain(), 140_000);
        assert_eq!(
            out.pool,
            Pool {
                qty: sh(400),
                acb: 825_000
            }
        );
        // $8,250 / 400 = $20.625, $20.63 rounded as the guide shows it.
        assert_eq!(apportion(out.pool.acb, 1, 400), 2_063);
    }

    /// T4037, "Identical properties", Example 2 (mutual fund units with
    /// reinvested distributions, four decimals of a unit): $15,000 for
    /// 833.3333 units, $1,170.00 for 59.8466, $1,455.30 for 70.5429 →
    /// $17,625.30 for 963.7228. The guide then takes 400 units out at the
    /// per-unit ACB rounded to the cent ($18.29, $7,316.00); StockWise
    /// apportions the pool exactly ($17,625.30 × 400 / 963.7228 =
    /// $7,315.51), so the pool left ($10,309.79) differs from the guide's
    /// by 49 cents.
    #[test]
    fn t4037_identical_properties_example_2_fractional_units() {
        let u = |x: f64| crate::tax_pool::qty_units(x);
        let trades = [
            Trade::buy(d("2001-01-02"), u(833.3333), 1_500_000),
            Trade::buy(d("2001-12-31"), u(59.8466), 117_000),
            Trade::buy(d("2002-12-31"), u(70.5429), 145_530),
            Trade::sell(d("2008-06-02"), u(400.0), 720_000, 0),
        ];
        let out = acb_disposals(&trades);
        assert_eq!(out.disposals[0].acb, 731_551);
        assert_eq!(out.pool.qty, u(563.7228));
        assert_eq!(out.pool.acb, 1_762_530 - 731_551);
    }

    /// The superficial loss example of adjustedcostbase.ca ("Applying the
    /// superficial loss rule for a partial disposition of shares"), which
    /// applies CRA's proration: 100 shares bought at $3.00 on 2 January
    /// 2015, all sold at $2.00 on 9 April 2015 (a $100 loss), 25 bought
    /// back at $2.20 on 10 April 2015. S 100, P 25, B 25: 25/100 of the
    /// loss ($25) is superficial, $75 allowed, and the 25 shares' ACB is
    /// $55 + $25 = $80.
    #[test]
    fn superficial_loss_partial_repurchase() {
        let out = acb_disposals(&[
            Trade::buy(d("2015-01-02"), sh(100), 30_000),
            Trade::sell(d("2015-04-09"), sh(100), 20_000, 0),
            Trade::buy(d("2015-04-10"), sh(25), 5_500),
        ]);
        let x = &out.disposals[0];
        assert_eq!(x.raw_gain(), -10_000);
        let s = x.superficial.unwrap();
        assert_eq!((s.sold, s.bought, s.held_after), (sh(100), sh(25), sh(25)));
        assert_eq!(s.denied, 2_500);
        assert_eq!(s.added_on, d("2015-04-10"));
        assert_eq!(x.gain(), -7_500);
        assert_eq!(
            out.pool,
            Pool {
                qty: sh(25),
                acb: 8_000
            }
        );
    }

    /// The CRA formula (as TaxTips.ca and CIBC's guide work it): 50 shares
    /// sold at a $1,000 loss with 20 left at the end of the period, after
    /// buying 30 in the 30 days before the sale: least of (50, 30, 20) =
    /// 20, so 20/50 × $1,000 = $400 is superficial. Shares bought in the 30
    /// days before count, and the loss goes to the ACB on the sale day as
    /// the substitutes were already held.
    #[test]
    fn superficial_loss_with_shares_bought_before_the_sale() {
        let out = acb_disposals(&[
            Trade::buy(d("2023-01-03"), sh(40), 400_000),
            Trade::buy(d("2023-05-01"), sh(30), 300_000),
            Trade::sell(d("2023-05-15"), sh(50), 400_000, 0),
        ]);
        let x = &out.disposals[0];
        // ACB $100 a share: 50 × $100 = $5,000 against $4,000 proceeds.
        assert_eq!(x.raw_gain(), -100_000);
        let s = x.superficial.unwrap();
        assert_eq!((s.sold, s.bought, s.held_after), (sh(50), sh(30), sh(20)));
        assert_eq!(s.denied, 40_000);
        assert_eq!(s.added_on, d("2023-05-15"));
        assert_eq!(x.gain(), -60_000);
        // 20 shares: $2,000 of ACB plus the $400 denied.
        assert_eq!(
            out.pool,
            Pool {
                qty: sh(20),
                acb: 240_000
            }
        );
    }

    #[test]
    fn no_superficial_loss_without_a_repurchase_or_when_sold_out_by_day_30() {
        // Sold everything, nothing bought back: allowed.
        let out = acb_disposals(&[
            Trade::buy(d("2023-01-03"), sh(10), 100_000),
            Trade::sell(d("2023-03-01"), sh(10), 50_000, 0),
        ]);
        assert!(out.disposals[0].superficial.is_none());
        assert_eq!(out.disposals[0].gain(), -50_000);
        // Bought back 10 days later but sold again before day 30 (B = 0).
        let out = acb_disposals(&[
            Trade::buy(d("2023-01-03"), sh(10), 100_000),
            Trade::sell(d("2023-03-01"), sh(10), 50_000, 0),
            Trade::buy(d("2023-03-11"), sh(10), 60_000),
            Trade::sell(d("2023-03-20"), sh(10), 65_000, 0),
        ]);
        assert!(out.disposals[0].superficial.is_none());
        // A purchase 31 days after the sale is outside the period.
        let out = acb_disposals(&[
            Trade::buy(d("2023-01-03"), sh(10), 100_000),
            Trade::sell(d("2023-03-01"), sh(10), 50_000, 0),
            Trade::buy(d("2023-04-01"), sh(10), 60_000),
        ]);
        assert!(out.disposals[0].superficial.is_none());
        // 30 days after is inside: the whole loss is denied and carried
        // into the new shares' ACB.
        let out = acb_disposals(&[
            Trade::buy(d("2023-01-03"), sh(10), 100_000),
            Trade::sell(d("2023-03-01"), sh(10), 50_000, 0),
            Trade::buy(d("2023-03-31"), sh(10), 60_000),
        ]);
        let s = out.disposals[0].superficial.unwrap();
        assert_eq!(s.denied, 50_000);
        assert_eq!(out.disposals[0].gain(), 0);
        assert_eq!(
            out.pool,
            Pool {
                qty: sh(10),
                acb: 110_000
            }
        );
    }

    #[test]
    fn year_summary_takes_half_of_the_net_gain() {
        let gain = Disposal {
            date: d("2025-02-01"),
            qty: sh(10),
            proceeds: 300_000,
            outlays: 1_000,
            acb: 100_000,
            unmatched: 0,
            superficial: None,
        };
        let loss = Disposal {
            date: d("2025-03-01"),
            qty: sh(5),
            proceeds: 10_000,
            outlays: 0,
            acb: 60_000,
            unmatched: 0,
            superficial: None,
        };
        let s = summary(&[&gain, &loss], &[]);
        assert_eq!((s.gains, s.losses, s.net_gain), (1_990.0, 500.0, 1_490.0));
        assert_eq!(s.taxable_capital_gain, 745.0);
        assert_eq!(s.federal_tax_top_rate, 245.85);
        assert_eq!(s.net_capital_loss, 0.0);
        let s = summary(&[&loss], &[]);
        assert_eq!((s.taxable_capital_gain, s.net_capital_loss), (0.0, 250.0));
    }
}
