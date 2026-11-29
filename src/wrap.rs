//! `portfolio wrap`: a one-screen review of a calendar or financial year.
//!
//! Plain inputs only (the portfolio file, prices by date, the benchmark's
//! closes), so the period rule, the return maths and the redaction are
//! testable. `commands::checkup` fetches the prices and prints the card.
//!
//! The period return is a Modified Dietz return: the gain over the period
//! (end value less start value less net money added) over the start value
//! plus the money added, each flow weighted by the share of the period it
//! was invested. It is a money-weighted figure for the period, not
//! annualised. Amounts in other currencies are converted at today's rate.

use crate::portfolio::{Portfolio, Split};
use chrono::{Datelike, NaiveDate};
use serde::Serialize;

/// Which kind of year a period is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PeriodKind {
    Calendar,
    IndianFy,
}

/// The year under review. `end` may be after today: the card then covers
/// the year so far.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Period {
    pub kind: PeriodKind,
    pub label: String,
    pub start: NaiveDate,
    pub end: NaiveDate,
}

fn ymd(y: i32, m: u32, d: u32) -> Option<NaiveDate> {
    NaiveDate::from_ymd_opt(y, m, d)
}

impl Period {
    pub fn calendar(year: i32) -> Option<Self> {
        Some(Self {
            kind: PeriodKind::Calendar,
            label: year.to_string(),
            start: ymd(year, 1, 1)?,
            end: ymd(year, 12, 31)?,
        })
    }

    /// April `start_year` to March of the next year.
    pub fn indian_fy(start_year: i32) -> Option<Self> {
        Some(Self {
            kind: PeriodKind::IndianFy,
            label: format!("FY {}-{:02}", start_year, (start_year + 1).rem_euclid(100)),
            start: ymd(start_year, 4, 1)?,
            end: ymd(start_year + 1, 3, 31)?,
        })
    }

    /// `--year 2026`.
    pub fn parse_year(s: &str) -> Result<Self, String> {
        let y: i32 = s
            .trim()
            .parse()
            .map_err(|_| format!("`{s}` is not a year: use four digits, e.g. 2026"))?;
        if !(1990..=2100).contains(&y) {
            return Err(format!("{y} is out of range (1990 to 2100)"));
        }
        Self::calendar(y).ok_or_else(|| format!("{y} is not a valid year"))
    }

    /// `--fy 2026-27` (also `2026-2027` or `FY2026-27`).
    pub fn parse_fy(s: &str) -> Result<Self, String> {
        let t = s
            .trim()
            .trim_start_matches(['F', 'f'])
            .trim_start_matches(['Y', 'y']);
        let t = t.trim();
        let bad = || format!("`{s}` is not a financial year: use 2026-27");
        let (a, b) = t.split_once('-').ok_or_else(bad)?;
        let start: i32 = a.trim().parse().map_err(|_| bad())?;
        if a.trim().len() != 4 || !(1990..=2100).contains(&start) {
            return Err(bad());
        }
        let b = b.trim();
        let next_ok = match b.len() {
            2 => b.parse::<i32>().ok() == Some((start + 1) % 100),
            4 => b.parse::<i32>().ok() == Some(start + 1),
            _ => false,
        };
        if !next_ok {
            return Err(format!(
                "`{s}`: the second year must follow the first, e.g. 2026-27"
            ));
        }
        Self::indian_fy(start).ok_or_else(bad)
    }

    /// The default: the Indian financial year that contains `today` when
    /// the portfolio totals in rupees, else the calendar year of `today`.
    pub fn default_for(base_currency: &str, today: NaiveDate) -> Self {
        if base_currency.eq_ignore_ascii_case("INR") {
            let y = if today.month() >= 4 {
                today.year()
            } else {
                today.year() - 1
            };
            Self::indian_fy(y).expect("valid year")
        } else {
            Self::calendar(today.year()).expect("valid year")
        }
    }

    /// The last day covered: the period's end, or today when earlier.
    pub fn as_of(&self, today: NaiveDate) -> NaiveDate {
        self.end.min(today)
    }

    /// The day whose close values the start: the day before the period.
    pub fn opening(&self) -> NaiveDate {
        self.start.pred_opt().expect("valid date")
    }
}

/// The close on `date` or the last one before it (closes oldest first).
pub fn close_on(closes: &[(NaiveDate, f64)], date: NaiveDate) -> Option<f64> {
    let i = closes.partition_point(|(d, _)| *d <= date);
    (i > 0).then(|| closes[i - 1].1)
}

fn date(s: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()
}

/// One symbol over the period, in its own currency. Values are `None`
/// when shares were held but no price was known.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SymbolYear {
    pub symbol: String,
    pub start_value: Option<f64>,
    pub end_value: Option<f64>,
    pub bought: f64,
    pub sold: f64,
    pub dividends: f64,
    pub realized_gain: f64,
    /// Dated purchases (+) and sale proceeds (−), for the period return.
    pub flows: Vec<(NaiveDate, f64)>,
    /// Dated dividends paid out of the holding (−). Kept apart so a return
    /// without them can be compared with a price-only index.
    pub dividend_flows: Vec<(NaiveDate, f64)>,
    /// No exchange rate into the base currency: every amount is still in
    /// the symbol's own currency and stays out of the totals.
    pub unconverted: bool,
}

impl SymbolYear {
    /// End value less start value less net money put in.
    pub fn contribution(&self) -> Option<f64> {
        Some(self.end_value? - self.start_value? - self.bought + self.sold + self.dividends)
    }

    /// Contribution over the money at work (start value plus purchases).
    pub fn return_pct(&self) -> Option<f64> {
        let base = self.start_value? + self.bought;
        (base > 0.0).then(|| self.contribution().unwrap_or(0.0) / base * 100.0)
    }
}

/// The splits and bonus issues recorded on `symbol`'s lots and sales
/// (`2024-10-28:2:1`, `bonus:2024-10-28:2:1`), oldest first: on the lots
/// held, and on the lots sales were made from (a later sale's lot can be
/// the only record of a split after an earlier one).
pub fn recorded_splits(p: &Portfolio, symbol: &str) -> Vec<Split> {
    let sales = || {
        p.realized
            .iter()
            .filter(|s| s.symbol.eq_ignore_ascii_case(symbol))
    };
    let ids = p
        .holding(symbol)
        .into_iter()
        .flat_map(|h| h.lots.iter().flat_map(|l| l.adjustments.iter()))
        .chain(sales().flat_map(|s| s.bonuses.iter()))
        .chain(
            sales()
                .filter_map(|s| s.origin.as_ref())
                .flat_map(|o| o.adjustments.iter()),
        );
    let mut out: Vec<Split> = Vec::new();
    for id in ids {
        let id = id.strip_prefix("bonus:").unwrap_or(id);
        let mut parts = id.split(':');
        let (Some(d), Some(n), Some(m)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let (Ok(n), Ok(m)) = (n.parse::<f64>(), m.parse::<f64>()) else {
            continue;
        };
        let split = Split::new(d, n, m);
        if n > 0.0 && m > 0.0 && !out.iter().any(|s| s.id() == split.id()) {
            out.push(split);
        }
    }
    out.sort_by(|a, b| a.date.cmp(&b.date));
    out
}

/// Ex-dates of the bonus issues recorded on `symbol` (`bonus:` adjustments
/// on lots and `bonuses` on sales), not splits.
fn bonus_events(p: &Portfolio, symbol: &str) -> Vec<NaiveDate> {
    let ids = p
        .holding(symbol)
        .into_iter()
        .flat_map(|h| h.lots.iter().flat_map(|l| l.adjustments.iter()))
        .chain(
            p.realized
                .iter()
                .filter(|s| s.symbol.eq_ignore_ascii_case(symbol))
                .flat_map(|s| s.bonuses.iter()),
        );
    let mut out: Vec<NaiveDate> = ids
        .filter_map(|id| id.strip_prefix("bonus:")?.split(':').next())
        .filter_map(date)
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The ex-date of the bonus issue allotted on `allotted`: the latest
/// recorded bonus event on or before it, within 90 days (allotment follows
/// the ex-date by days). `None` when no bonus event is recorded: the sale
/// then counts from its allotment date.
fn bonus_ex_date(bonus_dates: &[NaiveDate], allotted: &str) -> Option<NaiveDate> {
    let allotted = date(allotted)?;
    bonus_dates
        .iter()
        .copied()
        .filter(|d| *d <= allotted && (allotted - *d).num_days() <= 90)
        .max()
}

/// Shares of `symbol` held at the end of `day`, in today's share count (the
/// count daily closes are adjusted to): open lots bought by then and sold
/// lots bought by then but sold after, with splits and bonus issues
/// recorded after `day` applied (see [`Portfolio::shares_on`]).
pub fn shares_at(p: &Portfolio, symbol: &str, day: NaiveDate) -> f64 {
    let day = day.format("%Y-%m-%d").to_string();
    let day = day.as_str();
    let splits = recorded_splits(p, symbol);
    let bonus_dates = bonus_events(p, symbol);
    // Splits not yet applied to a lot (it was recorded before them), and
    // bonus issues it received as a lot of their own after `day`: the
    // close of `day` is adjusted for both.
    let lot_factor = |l: &crate::portfolio::Lot| -> f64 {
        splits
            .iter()
            .filter(|s| {
                s.date.as_str() > l.date.as_str()
                    && (s.pending_for(l)
                        || (s.date.as_str() > day && l.adjustments.contains(&s.bonus_id())))
            })
            .map(Split::ratio)
            .product()
    };
    // A bonus lot counts from the event's ex-date, when the price adjusts,
    // not only from its allotment date.
    let counted_from = |l: &crate::portfolio::Lot| -> String {
        if l.source == crate::portfolio::BONUS_SOURCE
            && let Some(ex) = l
                .adjustments
                .iter()
                .filter_map(|a| a.split(':').next())
                .filter(|d| d.len() == 10)
                .min()
        {
            return ex.to_string().min(l.date.clone());
        }
        // Demerged shares count from the record date, not their tax date.
        l.held_from().to_string()
    };
    let open: f64 = p.holding(symbol).map_or(0.0, |h| {
        h.lots
            .iter()
            .filter(|l| counted_from(l).as_str() <= day)
            .map(|l| l.qty * lot_factor(l))
            .sum()
    });
    let sold: f64 = p
        .realized
        .iter()
        .filter(|s| s.symbol.eq_ignore_ascii_case(symbol))
        .filter(|s| {
            // Sold bonus shares count from their event's ex-date too.
            let from = if s.bonus_shares {
                bonus_ex_date(&bonus_dates, &s.buy_date)
                    .map(|d| d.format("%Y-%m-%d").to_string())
                    .unwrap_or_else(|| s.buy_date.clone())
            } else {
                s.held_from().to_string()
            };
            from.as_str() <= day && s.sell_date.as_str() > day
        })
        .map(|s| {
            // Every split after the sale applies to the sold quantity; a
            // bonus between `day` and the sale only when the lot got it.
            let after: f64 = splits
                .iter()
                .filter(|x| x.date > s.sell_date)
                .map(Split::ratio)
                .product();
            let bonus: f64 = splits
                .iter()
                .filter(|b| {
                    b.date.as_str() > day
                        && b.date <= s.sell_date
                        && s.bonuses.contains(&b.bonus_id())
                })
                .map(Split::ratio)
                .product();
            s.qty * after * bonus
        })
        .sum();
    open + sold
}

/// `symbol` over `period` up to `as_of`, valued at `start_price` (the close
/// before the period) and `end_price` (the close on `as_of`), in the
/// symbol's own currency.
pub fn symbol_year(
    p: &Portfolio,
    symbol: &str,
    period: &Period,
    as_of: NaiveDate,
    start_price: Option<f64>,
    end_price: Option<f64>,
) -> SymbolYear {
    symbol_year_in(
        p,
        symbol,
        period,
        as_of,
        start_price,
        end_price,
        None,
        &|_, _| Some(1.0),
    )
}

/// [`symbol_year`] in a base currency: `fx(day)` is the rate on that day
/// (start value at the opening's rate, end value at `as_of`'s, each
/// purchase, sale and dividend at its own date's). Without a rate the
/// year is left in the symbol's currency and marked `unconverted`.
pub fn symbol_year_in(
    p: &Portfolio,
    symbol: &str,
    period: &Period,
    as_of: NaiveDate,
    start_price: Option<f64>,
    end_price: Option<f64>,
    base: Option<&str>,
    fx: &dyn Fn(NaiveDate, Option<&str>) -> Option<f64>,
) -> SymbolYear {
    let missing = std::cell::Cell::new(false);
    // `fx(day, None)`: the holding's own currency; `Some(cur)`: an amount
    // recorded in another currency (a dividend paid in pounds).
    let in_currency = |d: NaiveDate, cur: Option<&str>| match fx(d, cur) {
        Some(r) => r,
        None => {
            missing.set(true);
            1.0
        }
    };
    let rate = |d: NaiveDate| in_currency(d, None);
    // A purchase paid in the base (`portfolio add --currency`): the rate
    // paid, per unit of the quote (pence for `GBp`).
    let quote_unit = crate::portfolio::symbol_currency(symbol).unwrap_or("");
    let paid_rate = |cur: Option<&str>, r: Option<f64>| -> Option<f64> {
        let (b, c, r) = (base?, cur?, r?);
        (c.eq_ignore_ascii_case(b) && r > 0.0)
            .then(|| r * crate::market::to_major(1.0, quote_unit).0)
    };
    let inside = |d: Option<NaiveDate>| d.is_some_and(|d| d >= period.start && d <= as_of);
    let value = |shares: f64, price: Option<f64>| {
        if shares.abs() < 1e-9 {
            Some(0.0)
        } else {
            price.map(|px| shares * px)
        }
    };
    // An endpoint worth nothing needs no exchange rate.
    let at = |day: NaiveDate, v: Option<f64>| match v {
        Some(v) if v.abs() > 1e-9 => Some(v * rate(day)),
        other => other,
    };
    let start_value = at(
        period.opening(),
        value(shares_at(p, symbol, period.opening()), start_price),
    );
    let end_value = at(as_of, value(shares_at(p, symbol, as_of), end_price));
    let mut y = SymbolYear {
        symbol: symbol.to_string(),
        start_value,
        end_value,
        ..Default::default()
    };
    if let Some(h) = p.holding(symbol) {
        for l in h.lots.iter().filter(|l| inside(date(&l.date))) {
            let d = date(&l.date).expect("checked");
            let gross = l.cost() + l.charges.unwrap_or(0.0);
            if gross.abs() <= 1e-12 {
                y.flows.push((d, 0.0));
                continue;
            }
            let r = paid_rate(l.fx_currency.as_deref(), l.fx_rate).unwrap_or_else(|| rate(d));
            let cost = gross * r;
            y.bought += cost;
            y.flows.push((d, cost));
        }
    }
    for s in p
        .realized
        .iter()
        .filter(|s| s.symbol.eq_ignore_ascii_case(symbol))
    {
        let (bought, sold) = (date(&s.buy_date), date(&s.sell_date));
        // Purchase charges go with the purchase, the sale's with the sale.
        let buy_cost = s.qty * s.buy_price + s.buy_charges();
        let paid = paid_rate(s.fx_currency.as_deref(), s.buy_fx_rate);
        if inside(bought) {
            let d = bought.expect("checked");
            if buy_cost.abs() <= 1e-12 {
                y.flows.push((d, 0.0));
            } else {
                let cost = buy_cost * paid.unwrap_or_else(|| rate(d));
                y.bought += cost;
                y.flows.push((d, cost));
            }
        }
        if inside(sold) {
            let d = sold.expect("checked");
            let r = rate(d);
            let proceeds = (s.qty * s.sell_price - s.sell_charges()) * r;
            y.sold += proceeds;
            // At the purchase's rate for the cost, the sale's for the rest.
            let cost_rate = paid.unwrap_or_else(|| bought.map_or(r, rate));
            y.realized_gain += proceeds - buy_cost * cost_rate;
            y.flows.push((d, -proceeds));
        }
    }
    for dv in p
        .dividends
        .iter()
        .filter(|d| d.symbol.eq_ignore_ascii_case(symbol) && inside(date(&d.ex_date)))
    {
        let d = date(&dv.ex_date).expect("checked");
        // In the currency it was paid in when recorded.
        let amount = dv.amount * in_currency(d, dv.currency.as_deref());
        y.dividends += amount;
        y.dividend_flows.push((d, -amount));
    }
    y.unconverted = missing.get();
    y
}

/// The money at work (start value plus weighted flows) must be at least
/// this share of the start value plus every purchase, or the Modified
/// Dietz return is not shown: a buy on the last day over an empty start
/// would divide by almost nothing.
pub const DIETZ_MIN_BASE_SHARE: f64 = 0.10;

/// Modified Dietz return (percent) from `start` (the close before the
/// period) to `end`: flows are money put in (+) or taken out (−).
pub fn modified_dietz(
    start_value: f64,
    end_value: f64,
    flows: &[(NaiveDate, f64)],
    opening: NaiveDate,
    as_of: NaiveDate,
) -> Option<f64> {
    let days = (as_of - opening).num_days() as f64;
    if days <= 0.0 {
        return None;
    }
    let net: f64 = flows.iter().map(|f| f.1).sum();
    let weighted: f64 = flows
        .iter()
        .map(|(d, a)| a * ((as_of - *d).num_days() as f64 / days).clamp(0.0, 1.0))
        .sum();
    let base = start_value + weighted;
    let scale = start_value.max(0.0) + flows.iter().map(|f| f.1.max(0.0)).sum::<f64>();
    (base > 0.0 && base >= DIETZ_MIN_BASE_SHARE * scale)
        .then(|| (end_value - start_value - net) / base * 100.0)
}

/// A winner or laggard.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Mover {
    pub symbol: String,
    /// Gain or loss over the period, base currency.
    pub contribution: Option<f64>,
    pub return_pct: Option<f64>,
    /// Share of the period's total gross gains and losses, percent (signed).
    pub share_pct: Option<f64>,
}

/// A slice of the portfolio by cap tier or sector.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Slice {
    pub name: String,
    pub weight_pct: f64,
}

/// The tax-year footer.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TaxFooter {
    pub year: String,
    pub days_left: i64,
    pub currency: String,
    pub exemption_limit: Option<f64>,
    pub exemption_remaining: Option<f64>,
    /// Share of the yearly exemption already used, percent.
    pub exemption_used_pct: Option<f64>,
    /// India: the next advance-tax date and the cumulative share due by it.
    pub next_advance_tax: Option<(NaiveDate, f64)>,
}

/// The year-in-review card.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WrapReport {
    pub period: Period,
    pub as_of: NaiveDate,
    pub base_currency: String,
    pub redacted: bool,
    pub return_pct: Option<f64>,
    pub benchmark: String,
    pub benchmark_return_pct: Option<f64>,
    /// Return less the benchmark's, basis points: with dividends against a
    /// total-return index, without them against a price index.
    pub alpha_bps: Option<f64>,
    /// The portfolio's return with dividends left out.
    pub price_return_pct: Option<f64>,
    /// The benchmark reinvests dividends (`^SP500TR`); false for a price index.
    pub benchmark_total_return: bool,
    pub start_value: Option<f64>,
    pub end_value: Option<f64>,
    pub capital_deployed: Option<f64>,
    pub withdrawn: Option<f64>,
    pub dividends: Option<f64>,
    pub realized_gain: Option<f64>,
    /// The cash-flow figures as a share of the money at work (start value
    /// plus purchases), percent; these stay in a redacted card.
    pub deployed_pct: Option<f64>,
    pub dividends_pct: Option<f64>,
    pub realized_gain_pct: Option<f64>,
    pub winners: Vec<Mover>,
    pub laggards: Vec<Mover>,
    pub cap_tiers: Vec<Slice>,
    pub top_sectors: Vec<Slice>,
    pub holdings: usize,
    pub effective_bets: f64,
    /// Guardrails clean out of those evaluated.
    pub checkup_clean: Option<(usize, usize)>,
    pub tax: Option<TaxFooter>,
    /// Symbols held in the period without a price, left out of the return.
    pub unpriced: Vec<String>,
    /// Symbols without an exchange rate, left out of every total.
    pub unconverted: Vec<String>,
    pub disclaimer: &'static str,
}

/// Said under every card.
pub const DISCLAIMER: &str = "A record of past figures from your recorded holdings, not a \
     recommendation. Returns are estimates from closing prices.";

/// The parts of the card that need a price book: per-symbol years in base
/// currency (`fx` converts a symbol's currency to the base).
pub struct Totals {
    pub return_pct: Option<f64>,
    /// The return with dividends left out (to compare with a price index).
    pub price_return_pct: Option<f64>,
    pub start_value: f64,
    pub end_value: f64,
    pub bought: f64,
    pub sold: f64,
    pub dividends: f64,
    pub realized_gain: f64,
    pub winners: Vec<Mover>,
    pub laggards: Vec<Mover>,
    pub unpriced: Vec<String>,
    pub unconverted: Vec<String>,
}

/// Sum symbol years (each already in the base currency) into the card's
/// totals, return, winners and laggards (`top` each).
pub fn totals(years: &[SymbolYear], period: &Period, as_of: NaiveDate, top: usize) -> Totals {
    let mut t = Totals {
        return_pct: None,
        price_return_pct: None,
        start_value: 0.0,
        end_value: 0.0,
        bought: 0.0,
        sold: 0.0,
        dividends: 0.0,
        realized_gain: 0.0,
        winners: Vec::new(),
        laggards: Vec::new(),
        unpriced: Vec::new(),
        unconverted: Vec::new(),
    };
    let mut flows = Vec::new();
    let mut dividend_flows = Vec::new();
    let mut movers = Vec::new();
    for y in years {
        if y.unconverted {
            t.unconverted.push(y.symbol.clone());
            continue;
        }
        t.bought += y.bought;
        t.sold += y.sold;
        t.dividends += y.dividends;
        t.realized_gain += y.realized_gain;
        match (y.start_value, y.end_value) {
            (Some(s), Some(e)) => {
                t.start_value += s;
                t.end_value += e;
                flows.extend(y.flows.iter().copied());
                dividend_flows.extend(y.dividend_flows.iter().copied());
                if let Some(c) = y.contribution().filter(|c| c.abs() > 1e-9) {
                    movers.push((y, c));
                }
            }
            _ => t.unpriced.push(y.symbol.clone()),
        }
    }
    t.price_return_pct =
        modified_dietz(t.start_value, t.end_value, &flows, period.opening(), as_of);
    flows.extend(dividend_flows);
    t.return_pct = modified_dietz(t.start_value, t.end_value, &flows, period.opening(), as_of);
    let gross: f64 = movers.iter().map(|(_, c)| c.abs()).sum();
    let mover = |(y, c): &(&SymbolYear, f64)| Mover {
        symbol: y.symbol.clone(),
        contribution: Some(*c),
        return_pct: y.return_pct(),
        share_pct: (gross > 0.0).then(|| c / gross * 100.0),
    };
    movers.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| a.0.symbol.cmp(&b.0.symbol))
    });
    t.winners = movers
        .iter()
        .filter(|m| m.1 > 0.0)
        .take(top)
        .map(mover)
        .collect();
    t.laggards = movers
        .iter()
        .rev()
        .filter(|m| m.1 < 0.0)
        .take(top)
        .map(mover)
        .collect();
    t
}

/// Benchmark return over the period (percent), from its closes.
pub fn benchmark_return(
    closes: &[(NaiveDate, f64)],
    period: &Period,
    as_of: NaiveDate,
) -> Option<f64> {
    let (a, b) = (
        close_on(closes, period.opening())?,
        close_on(closes, as_of)?,
    );
    (a > 0.0).then(|| (b / a - 1.0) * 100.0)
}

/// The next advance-tax date on or after `today` and the cumulative share
/// due by then.
pub fn next_advance_tax(today: NaiveDate) -> Option<(NaiveDate, f64)> {
    let fy = if today.month() >= 4 {
        today.year()
    } else {
        today.year() - 1
    };
    crate::tax::advance_tax_cutoffs(fy)
        .into_iter()
        .find(|(due, ..)| *due >= today)
        .map(|(due, _, _, pct)| (due, pct))
}

/// The same card with every absolute amount removed: returns, shares,
/// ratios and weights stay.
pub fn redact(r: &WrapReport) -> WrapReport {
    let mut out = r.clone();
    out.redacted = true;
    out.start_value = None;
    out.end_value = None;
    out.capital_deployed = None;
    out.withdrawn = None;
    out.dividends = None;
    out.realized_gain = None;
    for m in out.winners.iter_mut().chain(out.laggards.iter_mut()) {
        m.contribution = None;
    }
    if let Some(t) = &mut out.tax {
        t.exemption_limit = None;
        t.exemption_remaining = None;
    }
    out
}

fn money(v: f64, currency: &str) -> String {
    let c = Some(currency);
    let body = crate::display::group_number(&format!("{:.0}", v.abs()), crate::market::is_inr(c));
    let sign = if v < 0.0 { "-" } else { "" };
    format!("{sign}{}{}", crate::market::currency_symbol(c), body)
}

fn signed_money(v: f64, currency: &str) -> String {
    if v > 0.0 {
        format!("+{}", money(v, currency))
    } else {
        money(v, currency)
    }
}

fn pct(v: Option<f64>) -> String {
    v.map_or("–".into(), |v| format!("{v:+.1}%"))
}

/// The card as plain text lines. A redacted card has no amounts in it.
pub fn render(r: &WrapReport) -> Vec<String> {
    let cur = r.base_currency.as_str();
    let amount = |v: Option<f64>, share: Option<f64>, what: &str| match (r.redacted, v) {
        (false, Some(v)) => match share {
            Some(s) => format!("{} ({s:.1}% {what})", money(v, cur)),
            None => money(v, cur),
        },
        _ => share.map_or("–".into(), |s| format!("{s:.1}% {what}")),
    };
    let mut l = Vec::new();
    let through = if r.as_of < r.period.end {
        format!(" (to {})", r.as_of.format("%d %b %Y"))
    } else {
        String::new()
    };
    l.push(format!("Portfolio wrap — {}{}", r.period.label, through));
    l.push(String::new());
    // Against a price index the alpha compares the return without dividends.
    let ex_div = if r.benchmark_total_return {
        String::new()
    } else {
        format!(" ({} without dividends)", pct(r.price_return_pct))
    };
    l.push(format!(
        "Return          {}{}    {} {}    alpha {}",
        pct(r.return_pct),
        ex_div,
        r.benchmark,
        pct(r.benchmark_return_pct),
        r.alpha_bps.map_or("–".into(), |a| format!("{a:+.0} bps"))
    ));
    if !r.redacted
        && let (Some(s), Some(e)) = (r.start_value, r.end_value)
    {
        l.push(format!(
            "Value           {} → {}",
            money(s, cur),
            money(e, cur)
        ));
    }
    l.push(format!(
        "Deployed        {}",
        amount(r.capital_deployed, r.deployed_pct, "of the money at work")
    ));
    if !r.redacted
        && let Some(w) = r.withdrawn.filter(|w| *w > 0.0)
    {
        l.push(format!("Sale proceeds   {}", money(w, cur)));
    }
    l.push(format!(
        "Dividends       {}",
        amount(r.dividends, r.dividends_pct, "of the money at work")
    ));
    l.push(format!(
        "Realised gains  {}",
        match (r.redacted, r.realized_gain) {
            (false, Some(g)) => signed_money(g, cur),
            _ => r
                .realized_gain_pct
                .map_or("–".into(), |p| format!("{p:+.1}% of the money at work")),
        }
    ));
    let movers = |title: &str, list: &[Mover], l: &mut Vec<String>| {
        if list.is_empty() {
            return;
        }
        l.push(String::new());
        l.push(title.to_string());
        for m in list {
            let figure = match (r.redacted, m.contribution) {
                (false, Some(c)) => signed_money(c, cur),
                _ => m
                    .share_pct
                    .map_or("–".into(), |s| format!("{s:+.0}% of gains and losses")),
            };
            l.push(format!(
                "  {:<16} {:>8}  {}",
                m.symbol,
                pct(m.return_pct),
                figure
            ));
        }
    };
    movers("Top contributors", &r.winners, &mut l);
    movers("Top detractors", &r.laggards, &mut l);
    l.push(String::new());
    l.push(format!(
        "Diversification {} holdings, {:.1} effective bets",
        r.holdings, r.effective_bets
    ));
    let slices = |s: &[Slice]| {
        s.iter()
            .map(|s| format!("{} {:.0}%", s.name, s.weight_pct))
            .collect::<Vec<_>>()
            .join(" · ")
    };
    if !r.cap_tiers.is_empty() {
        l.push(format!("  Cap tiers     {}", slices(&r.cap_tiers)));
    }
    if !r.top_sectors.is_empty() {
        l.push(format!("  Top sectors   {}", slices(&r.top_sectors)));
    }
    if let Some((clean, total)) = r.checkup_clean {
        l.push(format!("  Checkup       {clean}/{total} guardrails clean"));
    }
    if let Some(t) = &r.tax {
        l.push(String::new());
        let mut line = format!("Tax ({})  {} days left", t.year, t.days_left);
        match (r.redacted, t.exemption_remaining, t.exemption_used_pct) {
            (false, Some(rem), _) => line.push_str(&format!(
                " · {} of the long-term exemption unused",
                money(rem, &t.currency)
            )),
            (_, _, Some(used)) => {
                line.push_str(&format!(" · {used:.0}% of the long-term exemption used"))
            }
            _ => {}
        }
        if let Some((due, share)) = t.next_advance_tax {
            line.push_str(&format!(
                " · next advance tax {} ({share:.0}% cumulative)",
                due.format("%d %b")
            ));
        }
        l.push(line);
    }
    if !r.unconverted.is_empty() {
        l.push(format!(
            "No exchange rate for {}: left out of every figure.",
            r.unconverted.join(", ")
        ));
    }
    if !r.unpriced.is_empty() {
        l.push(format!(
            "No price for {}: left out of the return.",
            r.unpriced.join(", ")
        ));
    }
    l.push(String::new());
    l.push(r.disclaimer.to_string());
    l
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::portfolio::{DividendReceived, Lot, Sale};

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    #[test]
    fn period_parsing() {
        let p = Period::parse_fy("2026-27").unwrap();
        assert_eq!((p.start, p.end), (d("2026-04-01"), d("2027-03-31")));
        assert_eq!(p.label, "FY 2026-27");
        assert_eq!(Period::parse_fy("FY2026-2027").unwrap(), p);
        assert_eq!(Period::parse_fy("fy 2026-27").unwrap(), p);
        assert_eq!(Period::parse_fy("1999-00").unwrap().end, d("2000-03-31"));
        for bad in ["2026-28", "2026", "26-27", "2026-2028", "abcd-ef"] {
            assert!(Period::parse_fy(bad).is_err(), "{bad}");
        }
        let y = Period::parse_year("2026").unwrap();
        assert_eq!((y.start, y.end), (d("2026-01-01"), d("2026-12-31")));
        assert!(Period::parse_year("26").is_err());
        assert!(Period::parse_year("next").is_err());
    }

    #[test]
    fn default_period_follows_the_base_currency() {
        let fy = Period::default_for("INR", d("2026-11-17"));
        assert_eq!(fy.label, "FY 2026-27");
        let early = Period::default_for("INR", d("2027-02-10"));
        assert_eq!(early.label, "FY 2026-27");
        let cal = Period::default_for("USD", d("2026-11-17"));
        assert_eq!(cal.kind, PeriodKind::Calendar);
        assert_eq!(cal.label, "2026");
        assert_eq!(cal.as_of(d("2026-11-17")), d("2026-11-17"));
        assert_eq!(cal.as_of(d("2027-01-05")), d("2026-12-31"));
        assert_eq!(cal.opening(), d("2025-12-31"));
    }

    #[test]
    fn closes_on_or_before() {
        let c = vec![(d("2026-01-02"), 10.0), (d("2026-01-05"), 11.0)];
        assert_eq!(close_on(&c, d("2026-01-01")), None);
        assert_eq!(close_on(&c, d("2026-01-04")), Some(10.0));
        assert_eq!(close_on(&c, d("2026-01-05")), Some(11.0));
        assert_eq!(close_on(&c, d("2026-02-01")), Some(11.0));
    }

    #[test]
    fn dietz_matches_simple_return_without_flows() {
        let r = modified_dietz(100.0, 110.0, &[], d("2025-12-31"), d("2026-12-31")).unwrap();
        assert!((r - 10.0).abs() < 1e-9);
        // 100 added half way and the value ends at 220: gain 20 over 150.
        let r = modified_dietz(
            100.0,
            220.0,
            &[(d("2026-07-02"), 100.0)],
            d("2025-12-31"),
            d("2026-12-31"),
        )
        .unwrap();
        assert!((r - 20.0 / (100.0 + 100.0 * 182.0 / 365.0) * 100.0).abs() < 1e-9);
        assert_eq!(
            modified_dietz(0.0, 0.0, &[], d("2026-01-01"), d("2026-01-01")),
            None
        );
    }

    /// Bought 10 before the year, 5 more in it, sold 4 of the old lot in
    /// it, one dividend.
    fn fixture() -> Portfolio {
        let mut p = Portfolio::default();
        p.add_lot("AAA.NS", Lot::new(6.0, 100.0, "2025-06-01", "manual"));
        p.add_lot("AAA.NS", Lot::new(5.0, 120.0, "2026-05-10", "manual"));
        p.realized.push(Sale {
            symbol: "AAA.NS".into(),
            qty: 4.0,
            buy_date: "2025-06-01".into(),
            buy_price: 100.0,
            sell_date: "2026-08-01".into(),
            sell_price: 130.0,
            buy_date_estimated: false,
            source: "manual".into(),
            order_id: None,
            intraday: false,
            account: None,
            bonuses: Vec::new(),
            bonus_shares: false,
            charges: None,
            fx_currency: None,
            buy_fx_rate: None,
            origin: None,
        });
        p.dividends.push(DividendReceived {
            symbol: "AAA.NS".into(),
            ex_date: "2026-07-01".into(),
            per_share: 2.0,
            qty: 15.0,
            amount: 30.0,
            currency: Some("INR".into()),
        });
        p.dividends.push(DividendReceived {
            symbol: "AAA.NS".into(),
            ex_date: "2025-07-01".into(),
            per_share: 2.0,
            qty: 10.0,
            amount: 20.0,
            currency: Some("INR".into()),
        });
        p
    }

    #[test]
    fn shares_count_in_todays_units_after_a_split() {
        // 10 bought; 5 sold in February; the other 5 split 2:1 in June
        // (the lot now holds 10 at half the price).
        let mut p = Portfolio::default();
        let mut lot = Lot::new(10.0, 50.0, "2025-01-10", "manual");
        lot.adjustments.push("2026-06-01:2:1".into());
        p.add_lot("AAA.NS", lot);
        p.realized.push(Sale {
            symbol: "AAA.NS".into(),
            qty: 5.0,
            buy_date: "2025-01-10".into(),
            buy_price: 100.0,
            sell_date: "2026-02-01".into(),
            sell_price: 120.0,
            buy_date_estimated: false,
            source: "manual".into(),
            order_id: None,
            intraday: false,
            account: None,
            bonuses: Vec::new(),
            bonus_shares: false,
            charges: None,
            fx_currency: None,
            buy_fx_rate: None,
            origin: None,
        });
        assert_eq!(recorded_splits(&p, "AAA.NS").len(), 1);
        // Before the sale: 10 then = 20 in today's count.
        assert_eq!(shares_at(&p, "AAA.NS", d("2025-12-31")), 20.0);
        assert_eq!(shares_at(&p, "AAA.NS", d("2026-03-01")), 10.0);
        assert_eq!(shares_at(&p, "AAA.NS", d("2026-11-17")), 10.0);
        assert_eq!(shares_at(&p, "AAA.NS", d("2025-01-01")), 0.0);
    }

    #[test]
    fn a_bonus_the_day_after_counts_at_that_close() {
        // 10 held; a 1:1 bonus (ratio 2) with ex-date 1 Apr allotted as a
        // lot of its own. The 31 Mar close is adjusted for it: 20 shares.
        let mut p = Portfolio::default();
        let mut lot = Lot::new(10.0, 100.0, "2025-01-10", "manual");
        lot.adjustments.push("bonus:2026-04-01:2:1".into());
        p.add_lot("AAA.NS", lot);
        let mut bonus = Lot::new(10.0, 0.0, "2026-04-03", crate::portfolio::BONUS_SOURCE);
        bonus.adjustments.push("2026-04-01:2:1".into());
        p.add_lot("AAA.NS", bonus);
        assert_eq!(shares_at(&p, "AAA.NS", d("2026-03-31")), 20.0);
        // Between the ex-date and the allotment the bonus shares are owed
        // and the price already adjusted: still 20.
        assert_eq!(shares_at(&p, "AAA.NS", d("2026-04-01")), 20.0);
        assert_eq!(shares_at(&p, "AAA.NS", d("2026-04-03")), 20.0);
        // Valued at the adjusted closes, the holding keeps its value.
        let fy = Period::indian_fy(2026).unwrap();
        let y = symbol_year(&p, "AAA.NS", &fy, d("2026-04-02"), Some(50.0), Some(50.0));
        assert_eq!(y.start_value, Some(1000.0));
        assert_eq!(y.contribution(), Some(0.0));
    }

    #[test]
    fn a_sold_lot_keeps_the_bonus_it_received() {
        // 100 bought; 1:1 bonus ex 1 Apr, allotted 3 Apr; the original 100
        // sold on 10 Apr after the bonus.
        let mut p = Portfolio::default();
        let mut bonus = Lot::new(100.0, 0.0, "2026-04-03", crate::portfolio::BONUS_SOURCE);
        bonus.adjustments.push("2026-04-01:2:1".into());
        p.add_lot("AAA.NS", bonus);
        p.realized.push(Sale {
            symbol: "AAA.NS".into(),
            qty: 100.0,
            buy_date: "2025-01-10".into(),
            buy_price: 100.0,
            sell_date: "2026-04-10".into(),
            sell_price: 60.0,
            buy_date_estimated: false,
            source: "manual".into(),
            order_id: None,
            intraday: false,
            account: None,
            bonuses: vec!["bonus:2026-04-01:2:1".into()],
            bonus_shares: false,
            charges: None,
            fx_currency: None,
            buy_fx_rate: None,
            origin: None,
        });
        assert_eq!(shares_at(&p, "AAA.NS", d("2026-03-31")), 200.0);
        assert_eq!(shares_at(&p, "AAA.NS", d("2026-04-02")), 200.0);
        assert_eq!(shares_at(&p, "AAA.NS", d("2026-04-15")), 100.0);
    }

    #[test]
    fn sold_bonus_shares_count_from_the_ex_date() {
        // 10 bought; 1:1 bonus ex 1 Apr, allotted 3 Apr; all 20 sold 10 Apr.
        let sale =
            |qty: f64, buy: &str, price: f64, bonus_shares: bool, bonuses: Vec<String>| Sale {
                symbol: "AAA.NS".into(),
                qty,
                buy_date: buy.into(),
                buy_price: price,
                sell_date: "2026-04-10".into(),
                sell_price: 55.0,
                buy_date_estimated: false,
                source: "manual".into(),
                order_id: None,
                intraday: false,
                account: None,
                bonuses,
                bonus_shares,
                charges: None,
                fx_currency: None,
                buy_fx_rate: None,
                origin: None,
            };
        let mut p = Portfolio::default();
        p.realized.push(sale(
            10.0,
            "2025-01-10",
            100.0,
            false,
            vec!["bonus:2026-04-01:2:1".into()],
        ));
        p.realized.push(sale(10.0, "2026-04-03", 0.0, true, vec![]));
        assert_eq!(shares_at(&p, "AAA.NS", d("2026-03-31")), 20.0);
        assert_eq!(shares_at(&p, "AAA.NS", d("2026-04-01")), 20.0);
        assert_eq!(shares_at(&p, "AAA.NS", d("2026-04-03")), 20.0);
        assert_eq!(shares_at(&p, "AAA.NS", d("2026-04-10")), 0.0);
        // At adjusted closes of 50 the value holds between ex-date and allotment.
        let fy = Period::indian_fy(2026).unwrap();
        let y = symbol_year(&p, "AAA.NS", &fy, d("2026-04-02"), Some(50.0), Some(50.0));
        assert_eq!(y.start_value, Some(1000.0));
        assert_eq!(y.end_value, Some(1000.0));
    }

    #[test]
    fn a_split_between_ex_date_and_allotment_is_not_the_bonus() {
        let events = [d("2026-04-01")];
        // Only bonus events count: a 2 Apr split is not in the list.
        assert_eq!(bonus_ex_date(&events, "2026-04-03"), Some(d("2026-04-01")));
        // Too old, or none recorded: the allotment date is used.
        assert_eq!(bonus_ex_date(&events, "2026-08-01"), None);
        assert_eq!(bonus_ex_date(&[], "2026-04-03"), None);

        let mut p = Portfolio::default();
        let mut lot = Lot::new(10.0, 50.0, "2025-01-10", "manual");
        lot.adjustments.push("bonus:2026-04-01:2:1".into());
        lot.adjustments.push("2026-04-02:2:1".into());
        p.add_lot("AAA.NS", lot);
        p.realized.push(Sale {
            symbol: "AAA.NS".into(),
            qty: 10.0,
            buy_date: "2026-04-03".into(),
            buy_price: 0.0,
            sell_date: "2026-04-10".into(),
            sell_price: 55.0,
            buy_date_estimated: false,
            source: "manual".into(),
            order_id: None,
            intraday: false,
            account: None,
            bonuses: Vec::new(),
            bonus_shares: true,
            charges: None,
            fx_currency: None,
            buy_fx_rate: None,
            origin: None,
        });
        assert_eq!(bonus_events(&p, "AAA.NS"), [d("2026-04-01")]);
        // The sold bonus shares count from 1 Apr despite the 2 Apr split:
        // 10 on the lot plus 10 sold bonus shares.
        assert_eq!(shares_at(&p, "AAA.NS", d("2026-04-01")), 20.0);
        assert_eq!(shares_at(&p, "AAA.NS", d("2026-03-31")), 20.0);
    }

    #[test]
    fn a_pending_split_applied_in_memory_counts_once() {
        let mut p = Portfolio::default();
        p.add_lot(
            "BBB.NS",
            crate::portfolio::Lot::new(10.0, 200.0, "2026-01-05", "manual"),
        );
        let pending = crate::corp_actions::PendingSplits {
            by_symbol: vec![("BBB.NS".into(), vec![Split::new("2026-06-02", 2.0, 1.0)])],
            unchecked: vec![],
            not_in_price: vec![],
            demergers: vec![],
            demerger_conflicts: vec![],
        };
        let adj = pending.adjusted(&p);
        // In today's share count before and after the split: 20, never 40.
        assert_eq!(shares_at(&adj, "BBB.NS", d("2026-03-01")), 20.0);
        assert_eq!(shares_at(&adj, "BBB.NS", d("2026-08-01")), 20.0);
    }

    #[test]
    fn dietz_needs_a_minimum_base() {
        // Nothing at the start, a buy on the last day: no blown-up return.
        let opening = d("2025-12-31");
        let as_of = d("2026-12-31");
        let flows = vec![(d("2026-12-30"), 1000.0)];
        assert_eq!(modified_dietz(0.0, 1100.0, &flows, opening, as_of), None);
        // Bought mid-year: shown.
        let flows = vec![(d("2026-07-01"), 1000.0)];
        assert!(modified_dietz(0.0, 1100.0, &flows, opening, as_of).is_some());
    }

    #[test]
    fn a_foreign_year_uses_each_dates_rate_and_keeps_dividends_apart() {
        let p = fixture();
        let fy = Period::indian_fy(2026).unwrap();
        // Rate 2 before November, 3 from then on.
        let fx =
            |day: NaiveDate, _: Option<&str>| Some(if day < d("2026-11-01") { 2.0 } else { 3.0 });
        let y = symbol_year_in(
            &p,
            "AAA.NS",
            &fy,
            d("2026-11-17"),
            Some(110.0),
            Some(140.0),
            None,
            &fx,
        );
        assert_eq!(y.start_value, Some(2200.0));
        assert_eq!(y.end_value, Some(1540.0 * 3.0));
        assert!(!y.unconverted);
        assert!(!y.dividend_flows.is_empty());
        assert!(y.flows.iter().all(|f| !y.dividend_flows.contains(f)));
        let none = |_: NaiveDate, _: Option<&str>| None;
        let y = symbol_year_in(
            &p,
            "AAA.NS",
            &fy,
            d("2026-11-17"),
            Some(110.0),
            Some(140.0),
            None,
            &none,
        );
        assert!(y.unconverted);
    }

    #[test]
    fn a_dividend_converts_in_its_own_currency_and_a_paid_lot_at_its_rate() {
        let mut p = Portfolio::default();
        let mut lot = crate::portfolio::Lot::new(10.0, 100.0, "2026-06-01", "manual");
        lot.fx_currency = Some("INR".into());
        lot.fx_rate = Some(83.0);
        p.add_lot("DDD", lot);
        p.dividends.push(crate::portfolio::DividendReceived {
            symbol: "DDD".into(),
            ex_date: "2026-07-01".into(),
            per_share: 1.0,
            qty: 10.0,
            amount: 10.0,
            currency: Some("GBP".into()),
        });
        let fy = Period::indian_fy(2026).unwrap();
        let fx =
            |_: NaiveDate, cur: Option<&str>| Some(if cur == Some("GBP") { 100.0 } else { 80.0 });
        let y = symbol_year_in(
            &p,
            "DDD",
            &fy,
            d("2026-11-17"),
            Some(0.0),
            Some(110.0),
            Some("INR"),
            &fx,
        );
        // £10 at ₹100, not at the dollar's ₹80.
        assert_eq!(y.dividends, 1000.0);
        // Bought at the ₹83 paid, not the reference ₹80.
        assert_eq!(y.bought, 83_000.0);
    }

    #[test]
    fn a_holding_bought_in_the_period_needs_no_opening_rate() {
        let mut p = Portfolio::default();
        p.add_lot(
            "CCC",
            crate::portfolio::Lot::new(10.0, 100.0, "2026-06-01", "manual"),
        );
        let fy = Period::indian_fy(2026).unwrap();
        // No rate on the opening day; every later day has one.
        let fx = |day: NaiveDate, _: Option<&str>| (day > fy.opening()).then_some(80.0);
        let y = symbol_year_in(
            &p,
            "CCC",
            &fy,
            d("2026-11-17"),
            None,
            Some(110.0),
            None,
            &fx,
        );
        assert!(!y.unconverted);
        assert_eq!(y.start_value, Some(0.0));
        assert_eq!(y.end_value, Some(1100.0 * 80.0));
    }

    #[test]
    fn the_price_return_leaves_dividends_out() {
        let p = Period::calendar(2026).unwrap();
        let mut y = year("A", 100.0, 100.0);
        y.dividends = 5.0;
        y.dividend_flows = vec![(d("2026-06-30"), -5.0)];
        let t = totals(&[y], &p, d("2026-12-31"), 3);
        assert!((t.price_return_pct.unwrap()).abs() < 1e-9);
        assert!(t.return_pct.unwrap() > 4.9);
    }

    #[test]
    fn symbol_year_from_lots_sales_and_dividends() {
        let p = fixture();
        let fy = Period::indian_fy(2026).unwrap();
        assert_eq!(shares_at(&p, "AAA.NS", fy.opening()), 10.0);
        assert_eq!(shares_at(&p, "AAA.NS", d("2026-11-17")), 11.0);
        let y = symbol_year(&p, "AAA.NS", &fy, d("2026-11-17"), Some(110.0), Some(140.0));
        assert_eq!(y.start_value, Some(1100.0));
        assert_eq!(y.end_value, Some(1540.0));
        assert_eq!(y.bought, 600.0);
        assert_eq!(y.sold, 520.0);
        assert_eq!(y.dividends, 30.0);
        assert_eq!(y.realized_gain, 120.0);
        // 1540 - 1100 - 600 + 520 + 30.
        assert_eq!(y.contribution(), Some(390.0));
        assert!((y.return_pct().unwrap() - 390.0 / 1700.0 * 100.0).abs() < 1e-9);
        // No price where shares were held: unpriced.
        let y = symbol_year(&p, "AAA.NS", &fy, d("2026-11-17"), None, Some(140.0));
        assert_eq!(y.contribution(), None);
        // Nothing held at the start: a zero start value needs no price.
        let y = symbol_year(
            &p,
            "AAA.NS",
            &Period::calendar(2024).unwrap(),
            d("2024-12-31"),
            None,
            None,
        );
        assert_eq!((y.start_value, y.end_value), (Some(0.0), Some(0.0)));
    }

    fn year(sym: &str, start: f64, end: f64) -> SymbolYear {
        SymbolYear {
            symbol: sym.into(),
            start_value: Some(start),
            end_value: Some(end),
            ..Default::default()
        }
    }

    #[test]
    fn totals_rank_winners_and_laggards() {
        let p = Period::calendar(2026).unwrap();
        let years = vec![
            year("A", 100.0, 150.0),
            year("B", 100.0, 80.0),
            year("C", 100.0, 110.0),
            year("D", 100.0, 100.0),
            SymbolYear {
                symbol: "E".into(),
                start_value: None,
                end_value: Some(5.0),
                ..Default::default()
            },
        ];
        let t = totals(&years, &p, d("2026-12-31"), 2);
        assert_eq!(t.unpriced, ["E"]);
        assert!((t.return_pct.unwrap() - 10.0).abs() < 1e-9);
        let w: Vec<&str> = t.winners.iter().map(|m| m.symbol.as_str()).collect();
        assert_eq!(w, ["A", "C"]);
        assert_eq!(t.laggards[0].symbol, "B");
        // Gross gains and losses: 50 + 20 + 10.
        assert!((t.winners[0].share_pct.unwrap() - 62.5).abs() < 1e-9);
        assert!((t.laggards[0].share_pct.unwrap() + 25.0).abs() < 1e-9);
    }

    #[test]
    fn unconverted_amounts_stay_out_of_totals() {
        let p = Period::calendar(2026).unwrap();
        let mut usd = year("AAPL", 100.0, 120.0);
        usd.bought = 1_000.0;
        usd.unconverted = true;
        let mut inr = year("TCS.NS", 100.0, 110.0);
        inr.bought = 50.0;
        let t = totals(&[usd, inr], &p, d("2026-12-31"), 3);
        assert_eq!(t.unconverted, ["AAPL"]);
        assert_eq!(t.bought, 50.0);
        assert_eq!(t.start_value, 100.0);
    }

    #[test]
    fn benchmark_and_advance_tax() {
        let c = vec![(d("2025-12-31"), 200.0), (d("2026-12-31"), 230.0)];
        let p = Period::calendar(2026).unwrap();
        assert!((benchmark_return(&c, &p, d("2026-12-31")).unwrap() - 15.0).abs() < 1e-9);
        assert_eq!(
            next_advance_tax(d("2026-11-17")),
            Some((d("2026-12-15"), 75.0))
        );
        assert_eq!(
            next_advance_tax(d("2027-01-10")),
            Some((d("2027-03-15"), 100.0))
        );
        assert_eq!(next_advance_tax(d("2027-03-20")), None);
    }

    fn card() -> WrapReport {
        WrapReport {
            period: Period::indian_fy(2026).unwrap(),
            as_of: d("2026-11-17"),
            base_currency: "INR".into(),
            redacted: false,
            return_pct: Some(14.2),
            benchmark: "NIFTY 50".into(),
            benchmark_return_pct: Some(9.1),
            alpha_bps: Some(510.0),
            price_return_pct: Some(14.0),
            benchmark_total_return: false,
            start_value: Some(1_423_456.0),
            end_value: Some(1_682_345.0),
            capital_deployed: Some(182_400.0),
            withdrawn: Some(52_000.0),
            dividends: Some(8_765.0),
            realized_gain: Some(82_400.0),
            deployed_pct: Some(11.4),
            dividends_pct: Some(0.5),
            realized_gain_pct: Some(5.1),
            winners: vec![Mover {
                symbol: "AAA.NS".into(),
                contribution: Some(97_531.0),
                return_pct: Some(31.0),
                share_pct: Some(45.0),
            }],
            laggards: vec![Mover {
                symbol: "BBB.NS".into(),
                contribution: Some(-24_680.0),
                return_pct: Some(-12.0),
                share_pct: Some(-11.0),
            }],
            cap_tiers: vec![Slice {
                name: "Large".into(),
                weight_pct: 70.0,
            }],
            top_sectors: vec![Slice {
                name: "Technology".into(),
                weight_pct: 30.0,
            }],
            holdings: 12,
            effective_bets: 8.4,
            checkup_clean: Some((14, 16)),
            tax: Some(TaxFooter {
                year: "FY 2026-27".into(),
                days_left: 134,
                currency: "INR".into(),
                exemption_limit: Some(125_000.0),
                exemption_remaining: Some(42_600.0),
                exemption_used_pct: Some(65.9),
                next_advance_tax: Some((d("2026-12-15"), 75.0)),
            }),
            unpriced: vec![],
            unconverted: vec![],
            disclaimer: DISCLAIMER,
        }
    }

    #[test]
    fn plain_card_shows_amounts() {
        let text = render(&card()).join("\n");
        assert!(text.contains("₹14,23,456"), "{text}");
        assert!(text.contains("+₹82,400"), "{text}");
        assert!(text.contains("₹42,600"), "{text}");
        assert!(text.contains("14/16 guardrails clean"));
    }

    #[test]
    fn redacted_card_leaks_no_amounts() {
        let r = redact(&card());
        let text = render(&r).join("\n");
        let json = serde_json::to_string(&r).unwrap();
        for out in [&text, &json] {
            for sym in ["₹", "$", "£", "€", "Rs"] {
                assert!(!out.contains(sym), "`{sym}` in {out}");
            }
            for amount in [
                "1423456",
                "14,23,456",
                "1682345",
                "182400",
                "52000",
                "8765",
                "82400",
                "97531",
                "24680",
                "42600",
                "125000",
                "1,25,000",
            ] {
                assert!(!out.contains(amount), "`{amount}` in {out}");
            }
        }
        // Returns, shares and ratios stay.
        assert!(text.contains("+14.2%"));
        assert!(text.contains("+510 bps"));
        assert!(text.contains("11.4% of the money at work"));
        assert!(text.contains("+45% of gains and losses"));
        assert!(text.contains("66% of the long-term exemption used"));
        assert!(r.redacted);
    }
}
