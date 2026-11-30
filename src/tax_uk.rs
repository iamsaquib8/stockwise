//! UK capital gains tax on shares: HMRC's share identification rules and the
//! Section 104 holding, with the annual exempt amount and the rates of the
//! tax year.
//!
//! A disposal is matched, in this order (TCGA 1992 s. 105 and s. 106A;
//! HMRC helpsheet HS284 and Capital Gains Manual CG51560):
//!
//! 1. **Same day**: shares of the same company acquired on the day of the
//!    disposal. All acquisitions on one day count as one acquisition, all
//!    disposals on one day as one disposal (s. 105(1)).
//! 2. **Next 30 days** ("bed and breakfasting"): shares acquired in the 30
//!    days after the disposal, earliest first (s. 106A(5)); an earlier
//!    disposal is matched first. The day after the disposal is the first of
//!    the 30, so a purchase 31 days on is outside (CG51560, Example 3).
//! 3. **The Section 104 holding**: everything else, at its average cost.
//!    Acquisitions not matched by rules 1 and 2 join the holding; a
//!    disposal from it takes `cost × shares sold / shares held` (HS284,
//!    Example 3) and the holding keeps the rest.
//!
//! Shares acquired in the 30 days after a disposal and matched with it never
//! join the holding. Assumes UK residence throughout (the 30-day rule does
//! not apply to shares acquired while not resident) and that no ISA, SIPP or
//! other wrapper holds the shares.

use crate::money::from_minor;
use crate::tax_pool::{Side, SymbolTrades, Trade, apportion, qty_shares};
use chrono::{Datelike, Days, NaiveDate};
use serde::Serialize;

/// Days after a disposal in which an acquisition is matched with it.
pub const BED_AND_BREAKFAST_DAYS: u64 = 30;

/// Which rule matched part of a disposal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Rule {
    /// Acquired on the day of the disposal (s. 105).
    #[serde(rename = "same-day")]
    SameDay,
    /// Acquired in the 30 days after the disposal (s. 106A(5)).
    #[serde(rename = "30-day")]
    BedAndBreakfast,
    /// The Section 104 holding (s. 104).
    #[serde(rename = "section-104")]
    Section104,
    /// More shares sold than the records hold: the shortfall is costed at
    /// nothing, so the gain is not understated, and a note says so.
    #[serde(rename = "unmatched")]
    Unmatched,
}

impl Rule {
    pub fn label(self) -> &'static str {
        match self {
            Self::SameDay => "same day",
            Self::BedAndBreakfast => "30-day",
            Self::Section104 => "s104 pool",
            Self::Unmatched => "unmatched",
        }
    }
}

/// Part of a disposal matched by one rule. Money in pence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    pub rule: Rule,
    /// The acquisition day for a same-day or 30-day match.
    pub acquired: Option<NaiveDate>,
    /// Millionths of a share.
    pub qty: i64,
    /// This part's share of the gross proceeds.
    pub proceeds: i64,
    /// This part's share of the disposal costs.
    pub charges: i64,
    /// The acquisition cost matched (allowable expenditure).
    pub cost: i64,
}

impl Match {
    pub fn gain(&self) -> i64 {
        self.proceeds - self.charges - self.cost
    }
}

/// One day's disposal of one company's shares. Money in pence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disposal {
    pub date: NaiveDate,
    pub qty: i64,
    /// Gross proceeds.
    pub proceeds: i64,
    /// Incidental costs of the disposal.
    pub charges: i64,
    pub matches: Vec<Match>,
}

impl Disposal {
    /// Acquisition cost of the shares sold (what the matches took).
    pub fn cost(&self) -> i64 {
        self.matches.iter().map(|m| m.cost).sum()
    }

    /// Allowable costs as SA108 asks for them: acquisition cost plus the
    /// costs of the disposal.
    pub fn allowable_costs(&self) -> i64 {
        self.cost() + self.charges
    }

    pub fn gain(&self) -> i64 {
        self.proceeds - self.allowable_costs()
    }

    pub fn unmatched(&self) -> i64 {
        self.matches
            .iter()
            .filter(|m| m.rule == Rule::Unmatched)
            .map(|m| m.qty)
            .sum()
    }
}

/// A Section 104 holding: shares (millionths) and pooled cost (pence).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Pool {
    pub qty: i64,
    pub cost: i64,
}

impl Pool {
    /// Take `qty` shares out at the pool's average cost; returns their cost.
    /// The last shares take whatever cost is left.
    fn take(&mut self, qty: i64) -> i64 {
        let cost = if qty >= self.qty {
            self.cost
        } else {
            apportion(self.cost, qty, self.qty)
        };
        self.qty -= qty.min(self.qty);
        self.cost -= cost;
        cost
    }
}

/// Every disposal of one company's shares, matched, and the Section 104
/// holding left after the last trade.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub disposals: Vec<Disposal>,
    pub pool: Pool,
}

/// One day's acquisitions, as one acquisition (s. 105(1)).
struct Acquisition {
    date: NaiveDate,
    qty: i64,
    cost: i64,
}

impl Acquisition {
    fn take(&mut self, qty: i64) -> i64 {
        let cost = if qty >= self.qty {
            self.cost
        } else {
            apportion(self.cost, qty, self.qty)
        };
        self.qty -= qty.min(self.qty);
        self.cost -= cost;
        cost
    }
}

/// Match every disposal in `trades` (one company, any order) under the share
/// identification rules and run the Section 104 holding.
pub fn match_disposals(trades: &[Trade]) -> Outcome {
    // One acquisition and one disposal per day (s. 105(1)).
    let mut acqs: Vec<Acquisition> = Vec::new();
    let mut disps: Vec<(Disposal, i64)> = Vec::new();
    let mut sorted: Vec<&Trade> = trades.iter().collect();
    sorted.sort_by_key(|t| t.date);
    for t in sorted {
        match t.side {
            Side::Buy => match acqs.last_mut() {
                Some(a) if a.date == t.date => {
                    a.qty += t.qty;
                    a.cost += t.amount;
                }
                _ => acqs.push(Acquisition {
                    date: t.date,
                    qty: t.qty,
                    cost: t.amount,
                }),
            },
            Side::Sell => match disps.last_mut() {
                Some((d, left)) if d.date == t.date => {
                    d.qty += t.qty;
                    d.proceeds += t.amount;
                    d.charges += t.charges;
                    *left += t.qty;
                }
                _ => disps.push((
                    Disposal {
                        date: t.date,
                        qty: t.qty,
                        proceeds: t.amount,
                        charges: t.charges,
                        matches: Vec::new(),
                    },
                    t.qty,
                )),
            },
        }
    }

    // 1. Same day.
    for (d, left) in disps.iter_mut() {
        if let Some(a) = acqs.iter_mut().find(|a| a.date == d.date && a.qty > 0) {
            let q = (*left).min(a.qty);
            if q > 0 {
                let cost = a.take(q);
                d.matches.push(Match {
                    rule: Rule::SameDay,
                    acquired: Some(a.date),
                    qty: q,
                    proceeds: 0,
                    charges: 0,
                    cost,
                });
                *left -= q;
            }
        }
    }
    // 2. The 30 days after, earliest disposal first, earliest acquisition first.
    for (d, left) in disps.iter_mut() {
        let last = d.date + Days::new(BED_AND_BREAKFAST_DAYS);
        for a in acqs
            .iter_mut()
            .filter(|a| a.date > d.date && a.date <= last && a.qty > 0)
        {
            if *left == 0 {
                break;
            }
            let q = (*left).min(a.qty);
            let cost = a.take(q);
            d.matches.push(Match {
                rule: Rule::BedAndBreakfast,
                acquired: Some(a.date),
                qty: q,
                proceeds: 0,
                charges: 0,
                cost,
            });
            *left -= q;
        }
    }
    // 3. The Section 104 holding, in date order: what is left of each day's
    // acquisition joins it; what is left of each disposal comes out of it.
    let mut pool = Pool::default();
    let mut ai = 0;
    for (d, left) in disps.iter_mut() {
        while ai < acqs.len() && acqs[ai].date <= d.date {
            pool.qty += acqs[ai].qty;
            pool.cost += acqs[ai].cost;
            ai += 1;
        }
        if *left > 0 && pool.qty > 0 {
            let q = (*left).min(pool.qty);
            let cost = pool.take(q);
            d.matches.push(Match {
                rule: Rule::Section104,
                acquired: None,
                qty: q,
                proceeds: 0,
                charges: 0,
                cost,
            });
            *left -= q;
        }
        if *left > 0 {
            d.matches.push(Match {
                rule: Rule::Unmatched,
                acquired: None,
                qty: *left,
                proceeds: 0,
                charges: 0,
                cost: 0,
            });
            *left = 0;
        }
    }
    for a in &acqs[ai..] {
        pool.qty += a.qty;
        pool.cost += a.cost;
    }
    // Each part's share of the proceeds and costs of disposal, by shares;
    // the last part takes the rest, so the parts add up exactly.
    let disposals = disps
        .into_iter()
        .map(|(mut d, _)| {
            let (mut proceeds, mut charges) = (d.proceeds, d.charges);
            let n = d.matches.len();
            for (i, m) in d.matches.iter_mut().enumerate() {
                if i + 1 == n {
                    m.proceeds = proceeds;
                    m.charges = charges;
                } else {
                    m.proceeds = apportion(d.proceeds, m.qty, d.qty);
                    m.charges = apportion(d.charges, m.qty, d.qty);
                    proceeds -= m.proceeds;
                    charges -= m.charges;
                }
            }
            d
        })
        .collect();
    Outcome { disposals, pool }
}

// ── Rates and the annual exempt amount ──

/// The day the CGT rates on shares rose (Autumn Budget 2024): 10% and 20%
/// before it, 18% and 24% from it.
pub fn rate_change_date() -> NaiveDate {
    NaiveDate::from_ymd_opt(2024, 10, 30).expect("valid date")
}

/// Basic and higher CGT rates on shares, in basis points, for a disposal on
/// `date`: 18% / 24% from 30 October 2024; 10% / 20% from 6 April 2016.
/// `None` before 6 April 2016 (not modelled).
pub fn rates_on(date: NaiveDate) -> Option<(i64, i64)> {
    if date >= rate_change_date() {
        Some((1_800, 2_400))
    } else if date >= NaiveDate::from_ymd_opt(2016, 4, 6).expect("valid date") {
        Some((1_000, 2_000))
    } else {
        None
    }
}

/// The annual exempt amount for an individual, in pence, for the tax year
/// starting 6 April of `start_year`: £3,000 from 2024-25, £6,000 in
/// 2023-24, £12,300 in 2020-21 to 2022-23, £12,000 in 2019-20, £11,700 in
/// 2018-19, £11,300 in 2017-18, £11,100 in 2016-17. `None` earlier.
pub fn annual_exempt_amount(start_year: i32) -> Option<i64> {
    let pounds = match start_year {
        y if y >= 2024 => 3_000,
        2023 => 6_000,
        2020..=2022 => 12_300,
        2019 => 12_000,
        2018 => 11_700,
        2017 => 11_300,
        2016 => 11_100,
        _ => return None,
    };
    Some(pounds * 100)
}

/// The UK tax year (6 April to 5 April) containing `day`.
pub fn tax_year_of(day: NaiveDate) -> (NaiveDate, NaiveDate) {
    crate::tax::Country::Uk.tax_year(day)
}

/// Gains of a part of the tax year taxed at one pair of rates. Money in pence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Period {
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    pub basic_bp: i64,
    pub higher_bp: i64,
    pub gains: i64,
    pub losses: i64,
    /// Losses of the year set off against this period's gains.
    pub losses_set_off: i64,
    pub exempt_used: i64,
    pub taxable: i64,
}

/// The year's set-off, exemption and tax. Money in pence.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct YearTax {
    pub gains: i64,
    pub losses: i64,
    pub net: i64,
    pub annual_exempt_amount: i64,
    pub exempt_used: i64,
    pub taxable: i64,
    /// Tax if every taxable gain is above the basic-rate band.
    pub tax_higher: i64,
    /// Tax if every taxable gain fits in the unused basic-rate band.
    pub tax_basic: i64,
    pub loss_carried_forward: i64,
    pub periods: Vec<Period>,
}

/// Set-off and tax for the tax year starting `start`, from each disposal's
/// date and gain (pence). Gains and losses of the year net; losses and the
/// annual exempt amount go first against the gains taxed at the higher
/// rates (after 29 October 2024 in 2024-25), which HMRC allows as the most
/// beneficial order. `None` for a year before 2016-17.
pub fn year_tax(start: NaiveDate, results: &[(NaiveDate, i64)]) -> Option<YearTax> {
    let (from, to) = tax_year_of(start);
    let aea = annual_exempt_amount(from.year())?;
    let change = rate_change_date();
    let mut periods: Vec<Period> = if change > from && change <= to {
        let (b0, h0) = rates_on(from)?;
        let (b1, h1) = rates_on(change)?;
        vec![
            Period {
                from: Some(from),
                to: change.pred_opt(),
                basic_bp: b0,
                higher_bp: h0,
                ..Period::default()
            },
            Period {
                from: Some(change),
                to: Some(to),
                basic_bp: b1,
                higher_bp: h1,
                ..Period::default()
            },
        ]
    } else {
        let (b, h) = rates_on(from)?;
        vec![Period {
            from: Some(from),
            to: Some(to),
            basic_bp: b,
            higher_bp: h,
            ..Period::default()
        }]
    };
    for &(day, gain) in results {
        // The last period that started by `day` (the first for a day
        // before the year, which callers do not pass).
        let i = periods
            .iter()
            .rposition(|p| p.from.is_none_or(|f| day >= f))
            .unwrap_or(0);
        let p = &mut periods[i];
        if gain >= 0 {
            p.gains += gain;
        } else {
            p.losses -= gain;
        }
    }
    let mut y = YearTax {
        gains: periods.iter().map(|p| p.gains).sum(),
        losses: periods.iter().map(|p| p.losses).sum(),
        annual_exempt_amount: aea,
        ..YearTax::default()
    };
    y.net = y.gains - y.losses;
    // Highest rates first.
    let mut order: Vec<usize> = (0..periods.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(periods[i].higher_bp));
    let mut losses = y.losses;
    let mut aea_left = aea;
    for &i in &order {
        let p = &mut periods[i];
        p.losses_set_off = losses.min(p.gains);
        losses -= p.losses_set_off;
        let after = p.gains - p.losses_set_off;
        p.exempt_used = aea_left.min(after);
        aea_left -= p.exempt_used;
        p.taxable = after - p.exempt_used;
    }
    y.loss_carried_forward = losses;
    y.exempt_used = aea - aea_left;
    y.taxable = periods.iter().map(|p| p.taxable).sum();
    y.tax_higher = periods
        .iter()
        .map(|p| apportion(p.taxable, p.higher_bp, 10_000))
        .sum();
    y.tax_basic = periods
        .iter()
        .map(|p| apportion(p.taxable, p.basic_bp, 10_000))
        .sum();
    y.periods = periods;
    Some(y)
}

// ── The schedule: `tax uk`, `tax export uk` ──

/// One match in a [`UkRow`], in pounds.
#[derive(Debug, Clone, Serialize)]
pub struct UkMatchRow {
    pub rule: Rule,
    pub acquired: Option<String>,
    pub quantity: f64,
    pub proceeds: f64,
    pub cost: f64,
    pub gain: f64,
}

/// One disposal (one company, one day) for SA108, in pounds.
#[derive(Debug, Clone, Serialize)]
pub struct UkRow {
    pub symbol: String,
    pub date_sold: String,
    pub quantity: f64,
    /// Gross disposal proceeds.
    pub proceeds: f64,
    /// Acquisition cost of the shares sold plus the costs of disposal.
    pub allowable_costs: f64,
    pub gain: f64,
    pub matches: Vec<UkMatchRow>,
    pub dates_estimated: bool,
}

/// A Section 104 holding after the last recorded trade, in pounds.
#[derive(Debug, Clone, Serialize)]
pub struct UkPoolRow {
    pub symbol: String,
    pub shares: f64,
    pub cost: f64,
    pub average_cost: f64,
}

/// Gains taxed at one pair of rates, in pounds.
#[derive(Debug, Clone, Serialize)]
pub struct UkPeriodRow {
    pub from: String,
    pub to: String,
    pub basic_rate: f64,
    pub higher_rate: f64,
    pub gains: f64,
    pub losses: f64,
    pub losses_set_off: f64,
    pub exempt_amount_used: f64,
    pub taxable_gain: f64,
}

/// SA108 totals and the estimate, in pounds.
#[derive(Debug, Clone, Serialize)]
pub struct UkSummary {
    pub disposals: usize,
    pub proceeds: f64,
    pub allowable_costs: f64,
    pub gains: f64,
    pub losses: f64,
    pub net_gain: f64,
    pub annual_exempt_amount: f64,
    pub exempt_amount_used: f64,
    pub taxable_gain: f64,
    /// At the higher rates (24%; 20% before 30 Oct 2024).
    pub tax_higher_rate: f64,
    /// At the basic rates (18%; 10% before 30 Oct 2024), if the gains fit in
    /// the unused basic-rate band.
    pub tax_basic_rate: f64,
    pub loss_carried_forward: f64,
    pub periods: Vec<UkPeriodRow>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UkSchedule {
    pub country: &'static str,
    pub tax_year: String,
    pub period_start: String,
    pub period_end: String,
    pub currency: &'static str,
    pub method: &'static str,
    pub disclaimer: &'static str,
    pub sales: Vec<UkRow>,
    pub summary: UkSummary,
    pub pools: Vec<UkPoolRow>,
    pub other_currency: Vec<String>,
    pub notes: Vec<String>,
}

fn r2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

fn bp_pct(bp: i64) -> f64 {
    bp as f64 / 100.0
}

/// The disposals of each symbol and its holding now.
pub fn outcomes(ledger: &crate::tax_pool::Ledger) -> Vec<(&SymbolTrades, Outcome)> {
    ledger
        .symbols
        .iter()
        .map(|s| (s, match_disposals(&s.trades)))
        .collect()
}

/// [`UkSummary`] for the tax year starting `start` from its disposals'
/// rows; `extra` adds hypothetical results (selling everything today).
pub fn summary(
    start: NaiveDate,
    rows: &[(NaiveDate, &Disposal)],
    extra: &[(NaiveDate, i64)],
) -> Option<UkSummary> {
    let results: Vec<(NaiveDate, i64)> = rows
        .iter()
        .map(|(d, x)| (*d, x.gain()))
        .chain(extra.iter().copied())
        .collect();
    let y = year_tax(start, &results)?;
    Some(UkSummary {
        disposals: rows.len() + extra.len(),
        proceeds: from_minor(rows.iter().map(|(_, x)| x.proceeds).sum()),
        allowable_costs: from_minor(rows.iter().map(|(_, x)| x.allowable_costs()).sum()),
        gains: from_minor(y.gains),
        losses: from_minor(y.losses),
        net_gain: from_minor(y.net),
        annual_exempt_amount: from_minor(y.annual_exempt_amount),
        exempt_amount_used: from_minor(y.exempt_used),
        taxable_gain: from_minor(y.taxable),
        tax_higher_rate: from_minor(y.tax_higher),
        tax_basic_rate: from_minor(y.tax_basic),
        loss_carried_forward: from_minor(y.loss_carried_forward),
        periods: y
            .periods
            .iter()
            .map(|p| UkPeriodRow {
                from: p.from.map(|d| d.to_string()).unwrap_or_default(),
                to: p.to.map(|d| d.to_string()).unwrap_or_default(),
                basic_rate: bp_pct(p.basic_bp),
                higher_rate: bp_pct(p.higher_bp),
                gains: from_minor(p.gains),
                losses: from_minor(p.losses),
                losses_set_off: from_minor(p.losses_set_off),
                exempt_amount_used: from_minor(p.exempt_used),
                taxable_gain: from_minor(p.taxable),
            })
            .collect(),
    })
}

/// SA108 workings for the tax year starting `start` from the ledger's
/// trades: every disposal in the year, matched, with the year's set-off and
/// tax, and the Section 104 holdings after the last trade. `None` for a
/// year before 2016-17 (rates not modelled).
pub fn schedule(ledger: &crate::tax_pool::Ledger, start: NaiveDate) -> Option<UkSchedule> {
    let (from, to) = tax_year_of(start);
    let mut rows = Vec::new();
    let mut pools = Vec::new();
    let mut notes = ledger.notes.clone();
    let mut in_year: Vec<(NaiveDate, Disposal)> = Vec::new();
    for (s, out) in outcomes(ledger) {
        for d in out
            .disposals
            .iter()
            .filter(|d| d.date >= from && d.date <= to)
        {
            if d.unmatched() > 0 {
                notes.push(format!(
                    "{}: {} of the shares sold on {} are not in the records (no purchase \
                     before or within 30 days after); costed at nil — check `stockwise \
                     portfolio lots {}`",
                    s.symbol,
                    qty_shares(d.unmatched()),
                    d.date,
                    s.symbol
                ));
            }
            rows.push(UkRow {
                symbol: s.symbol.clone(),
                date_sold: d.date.to_string(),
                quantity: qty_shares(d.qty),
                proceeds: from_minor(d.proceeds),
                allowable_costs: from_minor(d.allowable_costs()),
                gain: from_minor(d.gain()),
                matches: d
                    .matches
                    .iter()
                    .map(|m| UkMatchRow {
                        rule: m.rule,
                        acquired: m.acquired.map(|a| a.to_string()),
                        quantity: qty_shares(m.qty),
                        proceeds: from_minor(m.proceeds),
                        cost: from_minor(m.cost + m.charges),
                        gain: from_minor(m.gain()),
                    })
                    .collect(),
                dates_estimated: s.estimated_dates,
            });
            in_year.push((d.date, d.clone()));
        }
        if out.pool.qty > 0 {
            pools.push(UkPoolRow {
                symbol: s.symbol.clone(),
                shares: qty_shares(out.pool.qty),
                cost: from_minor(out.pool.cost),
                average_cost: r2(from_minor(out.pool.cost) / qty_shares(out.pool.qty)),
            });
        }
    }
    rows.sort_by(|a, b| (&a.date_sold, &a.symbol).cmp(&(&b.date_sold, &b.symbol)));
    let refs: Vec<(NaiveDate, &Disposal)> = in_year.iter().map(|(d, x)| (*d, x)).collect();
    let summary = summary(start, &refs, &[])?;
    notes.extend(standard_notes(from));
    if rows.iter().any(|r| r.dates_estimated) {
        notes.push(
            "Some purchase dates are estimated: the same-day and 30-day rules depend on \
             them. Fix them with `stockwise portfolio lots SYMBOL --lot N --date YYYY-MM-DD`"
                .into(),
        );
    }
    if !ledger.other_currency.is_empty() {
        notes.push(format!(
            "Not included (not in pounds): {}. HMRC taxes them in sterling at the \
             exchange rate of each trade, which StockWise does not convert yet",
            ledger.other_currency.join(", ")
        ));
    }
    let c = crate::tax::Country::Uk;
    Some(UkSchedule {
        country: c.name(),
        tax_year: c.tax_year_label(start),
        period_start: from.to_string(),
        period_end: to.to_string(),
        currency: "GBP",
        method: "same day, 30 days, Section 104 holding",
        disclaimer: crate::tax_export::DISCLAIMER,
        sales: rows,
        summary,
        pools,
        other_currency: ledger.other_currency.clone(),
        notes,
    })
}

/// The rules the estimate assumes, for the notes.
pub fn standard_notes(year_start: NaiveDate) -> Vec<String> {
    let mut notes = vec![
        "Shares matched by HMRC's rules: same day, then the 30 days after the sale, then \
         the Section 104 holding (TCGA 1992 s. 104-106A; HS284)"
            .to_string(),
        "Tax at the higher rate; the basic rate applies to gains that fit in your unused \
         basic-rate band (income decides it). Shares in an ISA or SIPP are not taxable: \
         keep them in another portfolio"
            .to_string(),
    ];
    if year_start.year() == 2024 {
        notes.push(
            "2024-25: disposals before 30 October 2024 at 10% / 20%, from 30 October at \
             18% / 24%. Losses and the exempt amount go against the later gains first"
                .to_string(),
        );
    }
    notes
}

/// SA108 worksheet as CSV: title block, one line per disposal and match,
/// totals, holdings and notes.
pub fn csv(s: &UkSchedule) -> String {
    let mut out = String::new();
    let mut line = |fields: &[&str]| out.push_str(&crate::output::csv_line(fields));
    line(&["StockWise SA108 (capital gains) worksheet", s.disclaimer]);
    line(&["Tax year", &s.tax_year]);
    line(&["Currency", s.currency]);
    line(&["Matching", s.method]);
    line(&[]);
    line(&[
        "Symbol",
        "Date sold",
        "Quantity",
        "Rule",
        "Acquired",
        "Proceeds",
        "Allowable costs",
        "Gain or (loss)",
    ]);
    let m = |x: f64| format!("{x:.2}");
    for r in &s.sales {
        line(&[
            &r.symbol,
            &r.date_sold,
            &r.quantity.to_string(),
            "disposal",
            "",
            &m(r.proceeds),
            &m(r.allowable_costs),
            &m(r.gain),
        ]);
        for x in &r.matches {
            line(&[
                &r.symbol,
                &r.date_sold,
                &x.quantity.to_string(),
                x.rule.label(),
                x.acquired.as_deref().unwrap_or(""),
                &m(x.proceeds),
                &m(x.cost),
                &m(x.gain),
            ]);
        }
    }
    line(&[]);
    let t = &s.summary;
    line(&["SA108", "Amount (GBP)"]);
    line(&["Number of disposals", &t.disposals.to_string()]);
    for (label, value) in [
        ("Disposal proceeds", t.proceeds),
        (
            "Allowable costs (including purchase price)",
            t.allowable_costs,
        ),
        ("Gains in the year, before losses", t.gains),
        ("Losses in the year", t.losses),
        ("Net gain or (loss)", t.net_gain),
        ("Annual exempt amount", t.annual_exempt_amount),
        ("Annual exempt amount used", t.exempt_amount_used),
        ("Taxable gain", t.taxable_gain),
        ("Estimated tax at the higher rate", t.tax_higher_rate),
        ("Estimated tax at the basic rate", t.tax_basic_rate),
        ("Loss to carry forward", t.loss_carried_forward),
    ] {
        line(&[label, &m(value)]);
    }
    for p in &t.periods {
        line(&[
            &format!(
                "{} to {} ({}% / {}%) taxable gain",
                p.from, p.to, p.basic_rate, p.higher_rate
            ),
            &m(p.taxable_gain),
        ]);
    }
    if !s.pools.is_empty() {
        line(&[]);
        line(&["Section 104 holding", "Shares", "Pool cost", "Average cost"]);
        for p in &s.pools {
            line(&[
                &p.symbol,
                &p.shares.to_string(),
                &m(p.cost),
                &m(p.average_cost),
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

    /// HMRC helpsheet HS284 (2025), Example 3, Ms Pierson's Lobster plc
    /// shares: 1,000 bought in April 2016 at 400p plus £150 dealing costs;
    /// 500 in September 2019 at 410p plus £80; 700 sold in May 2024 at 480p
    /// (£3,360) with £100 costs; 400 sold in February 2025 at 520p (£2,080)
    /// with £105 costs. HMRC works in whole pounds: allowable cost £2,931,
    /// gain £329, pool carried forward 800 shares / £3,349; then allowable
    /// cost £1,675, gain £300, pool 400 / £1,674. In pence the figures are
    /// the same to the pound.
    #[test]
    fn hs284_example_3_section_104_holding() {
        let trades = [
            Trade::buy(d("2016-04-15"), sh(1_000), 415_000),
            Trade::buy(d("2019-09-16"), sh(500), 213_000),
            Trade::sell(d("2024-05-20"), sh(700), 336_000, 10_000),
            Trade::sell(d("2025-02-17"), sh(400), 208_000, 10_500),
        ];
        let out = match_disposals(&trades);
        assert_eq!(out.disposals.len(), 2);
        let (a, b) = (&out.disposals[0], &out.disposals[1]);
        // £6,280 × 700 / 1,500 = £2,930.67 (HMRC: £2,931).
        assert_eq!(a.cost(), 293_067);
        assert_eq!(a.gain(), 32_933); // £329.33 (HMRC: £329)
        assert_eq!(a.matches.len(), 1);
        assert_eq!(a.matches[0].rule, Rule::Section104);
        // £3,349.33 × 400 / 800 = £1,674.67 (HMRC: £1,675).
        assert_eq!(b.cost(), 167_467);
        assert_eq!(b.gain(), 30_033); // £300.33 (HMRC: £300)
        // Pool: 400 shares, £1,674.66 (HMRC: £1,674).
        assert_eq!(
            out.pool,
            Pool {
                qty: sh(400),
                cost: 167_466
            }
        );
        // To the whole pound, HMRC's figures.
        assert_eq!(a.gain() / 100, 329);
        assert_eq!(b.gain() / 100, 300);
        assert_eq!((a.cost() + 50) / 100, 2_931);
        assert_eq!((b.cost() + 50) / 100, 1_675);
        // The 2024-25 tax year has both sales: May 2024 before the rate
        // change, February 2025 after it. £629.66 is under the £3,000
        // annual exempt amount: no tax.
        let y = year_tax(d("2024-04-06"), &[(a.date, a.gain()), (b.date, b.gain())]).unwrap();
        assert_eq!(y.net, 62_966);
        assert_eq!(y.exempt_used, 62_966);
        assert_eq!((y.taxable, y.tax_higher), (0, 0));
    }

    /// HS284 (2025), Example 2: Mr Schneider sells 4,000 Mesopotamia plc
    /// shares on 30 August 2024 for £6,000 and buys 500 on 11 September
    /// 2024 for £850. The 500 are matched with the sale (30-day rule):
    /// proceeds 500/4,000 × £6,000 = £750 against £850, a £100 loss. The
    /// other 3,500 come out of the Section 104 holding (9,500 shares; the
    /// helpsheet gives no cost, so £9,500 is used here), and the 500 never
    /// join it.
    #[test]
    fn hs284_example_2_bed_and_breakfast() {
        let trades = [
            Trade::buy(d("2010-01-04"), sh(9_500), 950_000),
            Trade::sell(d("2024-08-30"), sh(4_000), 600_000, 0),
            Trade::buy(d("2024-09-11"), sh(500), 85_000),
        ];
        let out = match_disposals(&trades);
        let x = &out.disposals[0];
        assert_eq!(x.matches.len(), 2);
        let bb = &x.matches[0];
        assert_eq!(bb.rule, Rule::BedAndBreakfast);
        assert_eq!(bb.acquired, Some(d("2024-09-11")));
        assert_eq!((bb.qty, bb.proceeds, bb.cost), (sh(500), 75_000, 85_000));
        assert_eq!(bb.gain(), -10_000);
        let pool = &x.matches[1];
        assert_eq!(pool.rule, Rule::Section104);
        assert_eq!(
            (pool.qty, pool.proceeds, pool.cost),
            (sh(3_500), 525_000, 350_000)
        );
        assert_eq!(x.gain(), 165_000);
        // 6,000 shares left in the holding at £1 each; the 500 bought on
        // 11 September are not in it.
        assert_eq!(
            out.pool,
            Pool {
                qty: sh(6_000),
                cost: 600_000
            }
        );
    }

    /// CG51560: a purchase 30 days after the sale is matched with it
    /// (Example 1: sold 1 July 2011, bought 31 July 2011); one 31 days after
    /// is not (Example 3: sold 28 February 2009, bought 31 March 2009).
    #[test]
    fn thirty_day_window_is_the_thirty_days_after_the_sale() {
        let inside = match_disposals(&[
            Trade::buy(d("2005-01-01"), sh(1_000), 100_000),
            Trade::sell(d("2011-07-01"), sh(1_000), 200_000, 0),
            Trade::buy(d("2011-07-31"), sh(1_000), 190_000),
        ]);
        assert_eq!(inside.disposals[0].matches[0].rule, Rule::BedAndBreakfast);
        assert_eq!(inside.disposals[0].cost(), 190_000);
        assert_eq!(
            inside.pool,
            Pool {
                qty: sh(1_000),
                cost: 100_000
            }
        );
        let outside = match_disposals(&[
            Trade::buy(d("2005-01-01"), sh(10_000), 1_000_000),
            Trade::sell(d("2009-02-28"), sh(2_000), 300_000, 0),
            Trade::buy(d("2009-03-31"), sh(3_000), 600_000),
        ]);
        assert_eq!(outside.disposals[0].matches.len(), 1);
        assert_eq!(outside.disposals[0].matches[0].rule, Rule::Section104);
        assert_eq!(outside.disposals[0].cost(), 200_000);
        assert_eq!(
            outside.pool,
            Pool {
                qty: sh(11_000),
                cost: 1_400_000
            }
        );
    }

    /// CG51560 Example 2: 2,500 shares in the pool; 1,700 sold on 27 March
    /// 2012, 500 bought on 30 March 2012. The 500 match 500 of the shares
    /// sold; the other 1,200 come out of the pool.
    #[test]
    fn same_day_first_then_thirty_days_then_the_pool() {
        let out = match_disposals(&[
            Trade::buy(d("2008-01-01"), sh(2_500), 250_000),
            Trade::sell(d("2012-03-27"), sh(1_700), 340_000, 0),
            Trade::buy(d("2012-03-30"), sh(500), 90_000),
        ]);
        let m = &out.disposals[0].matches;
        assert_eq!(m[0].rule, Rule::BedAndBreakfast);
        assert_eq!(m[0].qty, sh(500));
        assert_eq!(m[1].rule, Rule::Section104);
        assert_eq!((m[1].qty, m[1].cost), (sh(1_200), 120_000));
        assert_eq!(
            out.pool,
            Pool {
                qty: sh(1_300),
                cost: 130_000
            }
        );

        // A purchase on the day of a sale goes to that sale before an
        // earlier sale's 30 days can take it: 100 sold on 1 March, 100
        // sold and 150 bought on 10 March. The 10 March sale takes 100 of
        // the 150 (same day), the 1 March sale the other 50 (30 days), and
        // its other 50 come from the pool.
        let out = match_disposals(&[
            Trade::buy(d("2020-01-01"), sh(300), 30_000),
            Trade::sell(d("2021-03-01"), sh(100), 20_000, 0),
            Trade::sell(d("2021-03-10"), sh(100), 25_000, 0),
            Trade::buy(d("2021-03-10"), sh(150), 30_000),
        ]);
        let (a, b) = (&out.disposals[0], &out.disposals[1]);
        assert_eq!(b.matches.len(), 1);
        assert_eq!(b.matches[0].rule, Rule::SameDay);
        assert_eq!((b.matches[0].qty, b.cost()), (sh(100), 20_000));
        assert_eq!(a.matches[0].rule, Rule::BedAndBreakfast);
        assert_eq!((a.matches[0].qty, a.matches[0].cost), (sh(50), 10_000));
        assert_eq!(a.matches[1].rule, Rule::Section104);
        assert_eq!((a.matches[1].qty, a.matches[1].cost), (sh(50), 5_000));
        assert_eq!(
            out.pool,
            Pool {
                qty: sh(250),
                cost: 25_000
            }
        );
        // Proceeds split by shares between the matches, adding up exactly.
        assert_eq!(a.matches[0].proceeds + a.matches[1].proceeds, 20_000);
    }

    #[test]
    fn more_sold_than_held_is_costed_at_nil_and_flagged() {
        let out = match_disposals(&[
            Trade::buy(d("2020-01-01"), sh(10), 1_000),
            Trade::sell(d("2020-02-01"), sh(15), 3_000, 0),
        ]);
        let x = &out.disposals[0];
        assert_eq!(x.unmatched(), sh(5));
        assert_eq!(x.cost(), 1_000);
        assert_eq!(out.pool, Pool::default());
    }

    #[test]
    fn rates_and_exempt_amounts_by_date() {
        assert_eq!(rates_on(d("2024-10-29")), Some((1_000, 2_000)));
        assert_eq!(rates_on(d("2024-10-30")), Some((1_800, 2_400)));
        assert_eq!(rates_on(d("2026-11-30")), Some((1_800, 2_400)));
        assert_eq!(rates_on(d("2016-04-05")), None);
        assert_eq!(annual_exempt_amount(2026), Some(300_000));
        assert_eq!(annual_exempt_amount(2024), Some(300_000));
        assert_eq!(annual_exempt_amount(2023), Some(600_000));
        assert_eq!(annual_exempt_amount(2022), Some(1_230_000));
        assert_eq!(annual_exempt_amount(2015), None);
    }

    #[test]
    fn year_2024_25_splits_at_30_october_and_sets_off_against_the_later_gains_first() {
        let start = d("2024-04-06");
        // £10,000 gain in June (20%), £10,000 gain in December (24%), a
        // £2,000 loss in January. Loss and the £3,000 exemption go against
        // December's gains: £5,000 taxable at 24%, £10,000 at 20%.
        let y = year_tax(
            start,
            &[
                (d("2024-06-03"), 1_000_000),
                (d("2024-12-02"), 1_000_000),
                (d("2025-01-06"), -200_000),
            ],
        )
        .unwrap();
        assert_eq!((y.gains, y.losses, y.net), (2_000_000, 200_000, 1_800_000));
        assert_eq!(y.periods.len(), 2);
        assert_eq!(y.periods[0].taxable, 1_000_000);
        assert_eq!(y.periods[1].losses_set_off, 200_000);
        assert_eq!(y.periods[1].exempt_used, 300_000);
        assert_eq!(y.periods[1].taxable, 500_000);
        assert_eq!(y.taxable, 1_500_000);
        // 20% × £10,000 + 24% × £5,000 = £3,200; basic: 10% + 18% = £1,900.
        assert_eq!(y.tax_higher, 320_000);
        assert_eq!(y.tax_basic, 190_000);
        assert_eq!(y.loss_carried_forward, 0);
        // A year with one rate: losses beyond the gains carry forward.
        let y = year_tax(
            d("2025-04-06"),
            &[(d("2025-05-01"), 100_000), (d("2025-06-01"), -400_000)],
        )
        .unwrap();
        assert_eq!(y.periods.len(), 1);
        assert_eq!(
            (y.taxable, y.exempt_used, y.loss_carried_forward),
            (0, 0, 300_000)
        );
        assert!(year_tax(d("2015-04-06"), &[]).is_none());
    }

    #[test]
    fn schedule_reports_the_years_disposals_and_the_holdings_left() {
        let ledger = crate::tax_pool::Ledger {
            symbols: vec![SymbolTrades {
                symbol: "LOB.L".into(),
                currency: "GBp".into(),
                trades: vec![
                    Trade::buy(d("2016-04-15"), sh(1_000), 415_000),
                    Trade::buy(d("2019-09-16"), sh(500), 213_000),
                    Trade::sell(d("2024-05-20"), sh(700), 336_000, 10_000),
                    Trade::sell(d("2025-02-17"), sh(400), 208_000, 10_500),
                ],
                held: sh(400),
                estimated_dates: false,
            }],
            other_currency: vec!["AAPL".into()],
            notes: Vec::new(),
        };
        let s = schedule(&ledger, d("2024-04-06")).unwrap();
        assert_eq!(s.tax_year, "Tax year 2024-25");
        assert_eq!(s.sales.len(), 2);
        assert_eq!(s.sales[0].allowable_costs, 3_030.67);
        assert_eq!(s.sales[0].gain, 329.33);
        assert_eq!(s.summary.net_gain, 629.66);
        assert_eq!(s.summary.periods.len(), 2);
        assert_eq!(s.pools[0].shares, 400.0);
        assert_eq!(s.pools[0].cost, 1_674.66);
        assert!(s.notes.iter().any(|n| n.contains("AAPL")));
        let text = csv(&s);
        assert!(text.contains("s104 pool"), "{text}");
        assert!(text.contains("Annual exempt amount,3000.00"), "{text}");
        // Next year has neither sale.
        let s = schedule(&ledger, d("2025-04-06")).unwrap();
        assert!(s.sales.is_empty());
        assert_eq!(s.summary.annual_exempt_amount, 3_000.0);
    }
}
