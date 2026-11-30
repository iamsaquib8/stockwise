//! Equity compensation: RSU vests, ESPP purchases, their sales and the
//! vests still to come, kept in `equity_comp.json` next to the portfolio
//! (`stockwise equity-comp`).
//!
//! What it works out, from the records alone (no network):
//!
//! - **Cost basis.** An RSU share's basis is its fair market value (FMV) on
//!   the vest date: that value was taxed as wages at vest (US: Form W-2,
//!   IRS Pub 525 "Restricted Stock"; India: a perquisite under Sec.
//!   17(2)(vi), and the cost of acquisition under Sec. 49(2AA)). Shares sold
//!   to cover the tax at vest therefore have a gain of a few cents, not their
//!   whole price.
//! - **US ESPP dispositions** (IRC Sec. 423; Pub 525 "Employee stock purchase
//!   plan"; the figures on Form 3922). A sale more than 2 years after the
//!   offering (grant) date and more than 1 year after the purchase date is a
//!   *qualifying* disposition: ordinary income is the lesser of the discount
//!   at the offering date (FMV then less the price as if bought then, Form
//!   3922 box 3 less box 8) and the actual gain (sale price less price paid),
//!   never below zero. Any other sale is *disqualifying*: ordinary income is
//!   the FMV on the purchase date less the price paid, whatever the sale
//!   fetched. Either way the adjusted basis is the price paid plus that
//!   ordinary income, and the rest is a capital gain or loss.
//! - **The $0 basis problem.** Form 1099-B often shows $0 (RSUs) or only the
//!   price paid (ESPP) as the basis. A sale whose reported basis is below the
//!   adjusted basis is flagged with both figures (Form 8949, adjustment
//!   code B), so the income already taxed as wages is not taxed again.
//! - **India** (a resident with a foreign employer's shares): the
//!   perquisite at vest or purchase is FMV × shares (less the price paid for
//!   ESPP) in rupees, which is also the cost of acquisition. The shares are
//!   not listed in India, so a gain is long-term after 24 months (the rule
//!   `portfolio analyze` and `tax` already use for foreign shares).
//!
//! Amounts are integer minor units (cents, paise); shares and per-share
//! prices are exact six-place decimals ([`Dec`]).

pub mod parse;

use crate::tax::{Country, is_long_term};
use anyhow::{Result, bail};
use chrono::{Months, NaiveDate};
use parse::{Dec, Event, Plan};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

/// The ledger's file in the data directory (per portfolio, see
/// [`crate::portfolio::scoped_file`]).
pub const FILE: &str = "equity_comp.json";

/// File format version.
pub const SCHEMA_VERSION: u32 = 1;

/// The source recorded on portfolio lots and sales made from the ledger.
pub const SOURCE: &str = "import:equity-comp";

/// Employer stock above this share of the portfolio (or net worth) is noted.
pub const DEFAULT_WARN_PCT: f64 = 10.0;
/// ... and above this one it is a high concentration.
pub const DEFAULT_HIGH_PCT: f64 = 20.0;

/// Months a foreign (not listed in India) share must be held for a
/// long-term gain in India (Sec. 2(42A)).
pub const INDIA_LONG_TERM_MONTHS: u32 = 24;

/// Said under every report.
pub const DISCLAIMER: &str = "Estimates from your imported records, for education, not tax advice. \
     Check them against Form W-2, 1099-B and 3922 (US) or Form 16 and 12BA (India), and a tax professional.";

// ── The ledger ──

/// One recorded event, with the file it came from and the account the
/// shares are in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// `etrade`, `schwab`, `fidelity`, `shareworks`, `generic`, or
    /// `manual` for `equity-comp grant add`.
    pub source: String,
    /// The account the shares are held in, as portfolio lots record it.
    pub account: String,
    pub event: Event,
}

/// `equity_comp.json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Ledger {
    #[serde(default)]
    pub version: u32,
    /// The employer's ticker, for the concentration check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub employer: Option<String>,
    /// Concentration thresholds in percent (defaults 10 and 20).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warn_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub high_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries: Vec<Entry>,
}

/// What merging a file into the ledger did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Merged {
    pub added: usize,
    /// Already in the ledger (a file imported again, or overlapping files).
    pub already: usize,
}

impl Ledger {
    /// The active portfolio's ledger (empty if there is none yet).
    pub fn load() -> Result<Self> {
        Self::load_from(
            &crate::store::data_dir_location()?.join(crate::portfolio::scoped_file(FILE)),
        )
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        let ledger: Self = crate::store::load_from(path)?;
        ledger.check_version(path)?;
        Ok(ledger)
    }

    /// Change the active portfolio's ledger under its lock and save it.
    pub fn update<R>(change: impl FnOnce(&mut Self) -> Result<R>) -> Result<R> {
        Self::update_at(
            &crate::store::path(&crate::portfolio::scoped_file(FILE))?,
            change,
        )
    }

    pub fn update_at<R>(path: &Path, change: impl FnOnce(&mut Self) -> Result<R>) -> Result<R> {
        crate::store::update_at(path, |ledger: &mut Self| {
            ledger.check_version(path)?;
            let out = change(ledger)?;
            ledger.version = SCHEMA_VERSION;
            Ok(out)
        })
    }

    fn check_version(&self, path: &Path) -> Result<()> {
        if self.version > SCHEMA_VERSION {
            bail!(
                "{} was written by a newer StockWise (format {}). Upgrade StockWise to read it.",
                path.display(),
                self.version
            );
        }
        Ok(())
    }

    /// Add `events` from `source` held in `account`. An event already in
    /// the ledger is counted once, however often it is imported; two equal
    /// events in one file stay two.
    pub fn merge(&mut self, events: Vec<Event>, source: &str, account: &str) -> Merged {
        let mut out = Merged::default();
        let before = self.entries.clone();
        let mut seen: Vec<Event> = Vec::new();
        for event in events {
            let have = before
                .iter()
                .filter(|e| e.account == account && e.event == event)
                .count();
            let so_far = seen.iter().filter(|e| **e == event).count();
            seen.push(event.clone());
            if so_far < have {
                out.already += 1;
                continue;
            }
            self.entries.push(Entry {
                source: source.to_string(),
                account: account.to_string(),
                event,
            });
            out.added += 1;
        }
        out
    }

    /// Every symbol in the ledger, sorted.
    pub fn symbols(&self) -> Vec<String> {
        let mut s: Vec<String> = self
            .entries
            .iter()
            .map(|e| e.event.symbol().to_string())
            .collect();
        s.sort();
        s.dedup();
        s
    }

    /// The employer's ticker: the one set, else the only symbol recorded.
    pub fn employer_symbol(&self) -> Option<String> {
        self.employer
            .clone()
            .or_else(|| match self.symbols().as_slice() {
                [only] => Some(only.clone()),
                _ => None,
            })
    }

    pub fn thresholds(&self) -> (f64, f64) {
        (
            self.warn_pct.unwrap_or(DEFAULT_WARN_PCT),
            self.high_pct.unwrap_or(DEFAULT_HIGH_PCT),
        )
    }

    /// Shares of `symbol` still to vest after `today`.
    pub fn unvested(&self, symbol: &str, today: NaiveDate) -> Dec {
        let total: i64 = self
            .entries
            .iter()
            .filter_map(|e| match &e.event {
                Event::Scheduled(s) if s.symbol == symbol && s.date > today => Some(s.shares.0),
                _ => None,
            })
            .sum();
        Dec(total)
    }
}

// ── Rules ──

/// Whose rules apply: the investor's tax residence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Residence {
    Us,
    India,
    /// Basis at FMV only; US ESPP disposition rules are not applied.
    Other,
}

impl Residence {
    pub fn of(country: Option<Country>) -> Self {
        match country {
            Some(Country::Us) => Residence::Us,
            Some(Country::India) => Residence::India,
            _ => Residence::Other,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Residence::Us => "United States",
            Residence::India => "India",
            Residence::Other => "other (FMV basis only)",
        }
    }

    /// Months for a long-term gain on employer shares.
    pub fn long_term_months(self) -> u32 {
        match self {
            Residence::India => INDIA_LONG_TERM_MONTHS,
            _ => 12,
        }
    }
}

/// The first day a sale of ESPP shares is a qualifying disposition: after
/// both 2 years from the offering date and 1 year from the purchase date
/// (Pub 525: "the later of the 1-year period after the stock was
/// transferred to you or the 2-year period after the option was granted").
pub fn qualifies_from(offering: NaiveDate, purchase: NaiveDate) -> Option<NaiveDate> {
    let two = offering.checked_add_months(Months::new(24))?;
    let one = purchase.checked_add_months(Months::new(12))?;
    two.max(one).succ_opt()
}

/// Whether a sale on `sold` is a qualifying disposition.
pub fn is_qualifying(offering: NaiveDate, purchase: NaiveDate, sold: NaiveDate) -> bool {
    is_long_term(offering, sold, 24) && is_long_term(purchase, sold, 12)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    Qualifying,
    Disqualifying,
    /// Held over a year but the offering date is unknown.
    Unknown,
}

impl Disposition {
    pub fn label(self) -> &'static str {
        match self {
            Disposition::Qualifying => "qualifying",
            Disposition::Disqualifying => "disqualifying",
            Disposition::Unknown => "unknown (no offering date)",
        }
    }
}

/// An ESPP lot as the US rules need it (Form 3922).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EsppLot {
    pub offering_date: Option<NaiveDate>,
    pub purchase_date: NaiveDate,
    /// Box 5: price paid per share.
    pub price: Dec,
    /// Box 4: FMV per share on the purchase date.
    pub fmv: Dec,
    /// Box 3: FMV per share on the offering date.
    pub offering_fmv: Option<Dec>,
    /// Box 8, or FMV on the offering date less the plan discount.
    pub grant_price: Option<Dec>,
}

/// The US tax split of a sale of ESPP shares, in minor units.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EsppSplit {
    pub disposition: Disposition,
    /// Compensation income (W-2 wages); `None` when a figure it needs is
    /// missing.
    pub ordinary_income: Option<i64>,
    /// Price paid plus the ordinary income.
    pub basis: Option<i64>,
}

/// The price per share as if the option had been exercised on the offering
/// date: Form 3922 box 8, else the offering-date FMV less the discount.
pub fn grant_price(
    box8: Option<Dec>,
    offering_fmv: Option<Dec>,
    discount_pct: Option<Dec>,
) -> Option<Dec> {
    box8.or_else(|| {
        let fmv = offering_fmv?;
        let pay = Dec::units(100).checked_sub(discount_pct?)?;
        fmv.mul(pay)?.div(Dec::units(100))
    })
}

/// Split a sale of `shares` of `lot` on `sold` for `proceeds` (gross, minor
/// units) under IRC Sec. 423 as IRS Pub 525 describes it.
pub fn espp_split(lot: &EsppLot, shares: Dec, sold: NaiveDate, proceeds: i64) -> EsppSplit {
    let paid = shares.times_minor(lot.price);
    let disposition = if !is_long_term(lot.purchase_date, sold, 12) {
        Disposition::Disqualifying
    } else {
        match lot.offering_date {
            Some(o) if is_qualifying(o, lot.purchase_date, sold) => Disposition::Qualifying,
            Some(_) => Disposition::Disqualifying,
            None => Disposition::Unknown,
        }
    };
    let ordinary_income = match disposition {
        // FMV at purchase less the price paid, whatever the sale fetched.
        Disposition::Disqualifying => lot
            .fmv
            .checked_sub(lot.price)
            .and_then(|d| shares.times_minor(d))
            .map(|v| v.max(0)),
        // The lesser of the discount at the offering date and the gain.
        Disposition::Qualifying => (|| {
            let discount = shares
                .times_minor(lot.offering_fmv?.checked_sub(lot.grant_price?)?)?
                .max(0);
            let gain = proceeds.checked_sub(paid?)?.max(0);
            Some(discount.min(gain))
        })(),
        Disposition::Unknown => None,
    };
    EsppSplit {
        disposition,
        ordinary_income,
        basis: paid
            .zip(ordinary_income)
            .and_then(|(p, oi)| p.checked_add(oi)),
    }
}

/// `value` in `currency` minor units times `rate` rupees per unit, in paise.
fn to_paise(value: Option<Dec>, rate: Option<Dec>) -> Option<i64> {
    value?.times_minor(rate?)
}

/// Where a rupee rate came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RateSource {
    /// In the imported file (the employer's rate, e.g. SBI TT buying).
    File,
    /// The ECB reference rate for the day (Frankfurter): an estimate.
    Reference,
}

/// Rupees per unit of a currency on a day, when known.
pub type Rates<'a> = &'a dyn Fn(&str, NaiveDate) -> Option<Dec>;

/// A rupee rate: the one recorded with the event, else `reference`.
fn rate_for(
    given: Option<Dec>,
    currency: &str,
    day: NaiveDate,
    reference: Rates,
) -> (Option<Dec>, Option<RateSource>) {
    match given {
        Some(r) => (Some(r), Some(RateSource::File)),
        None => match reference(currency, day) {
            Some(r) => (Some(r), Some(RateSource::Reference)),
            None => (None, None),
        },
    }
}

/// A rate as a [`Dec`] (six places), from the `f64` the FX history keeps.
pub fn rate_dec(rate: f64) -> Option<Dec> {
    (rate.is_finite() && rate > 0.0)
        .then(|| Dec::parse(&format!("{rate:.6}")))
        .flatten()
}

// ── The book: lots acquired, sales matched to them ──

/// Shares acquired by a vest or purchase (or implied by a sale whose
/// vest or purchase is not in the ledger).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Acquired {
    pub symbol: String,
    pub account: String,
    pub plan: Plan,
    pub date: NaiveDate,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grant_id: Option<String>,
    /// Shares deposited.
    pub shares: Dec,
    /// Still held after the sales in the ledger.
    pub remaining: Dec,
    /// Cost basis per share: FMV at vest or purchase.
    pub fmv: Dec,
    /// ESPP: what Form 3922 says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub espp: Option<EsppInfo>,
    pub currency: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inr_rate: Option<Dec>,
    /// Built from a sale row: the vest or purchase is not in the ledger.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub implied: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct EsppInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offering_date: Option<NaiveDate>,
    pub price: Dec,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offering_fmv: Option<Dec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grant_price: Option<Dec>,
}

impl Acquired {
    fn espp_lot(&self) -> Option<EsppLot> {
        let e = self.espp?;
        Some(EsppLot {
            offering_date: e.offering_date,
            purchase_date: self.date,
            price: e.price,
            fmv: self.fmv,
            offering_fmv: e.offering_fmv,
            grant_price: e.grant_price,
        })
    }
}

/// One sale (or the part of one taken from one lot), with its basis.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Realized {
    pub symbol: String,
    pub account: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<Plan>,
    pub sold: NaiveDate,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acquired: Option<NaiveDate>,
    pub shares: Dec,
    /// Sold at vest or purchase to pay the tax.
    pub sell_to_cover: bool,
    pub currency: String,
    /// Gross proceeds.
    #[serde(serialize_with = "minor")]
    pub proceeds: i64,
    #[serde(serialize_with = "minor")]
    pub fees: i64,
    /// Adjusted cost basis (US: price paid plus ordinary income; RSU and
    /// India: FMV at vest or purchase). `None` when a figure is missing.
    #[serde(serialize_with = "minor_opt")]
    pub basis: Option<i64>,
    /// US ESPP: compensation income on the sale (W-2).
    #[serde(serialize_with = "minor_opt", skip_serializing_if = "Option::is_none")]
    pub ordinary_income: Option<i64>,
    /// Proceeds less fees less basis.
    #[serde(serialize_with = "minor_opt")]
    pub gain: Option<i64>,
    pub long_term: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disposition: Option<Disposition>,
    /// The basis the broker reported (Form 1099-B), when the file has it.
    #[serde(serialize_with = "minor_opt", skip_serializing_if = "Option::is_none")]
    pub reported_basis: Option<i64>,
    /// Why the reported basis should not be used as it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub basis_flag: Option<String>,
    /// India: the same sale in rupees.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub india: Option<IndiaSale>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// The lot the shares came from ([`Book::lots`]).
    #[serde(skip)]
    pub lot: Option<usize>,
    /// Price per share, for the portfolio's sale record.
    #[serde(skip)]
    pub price: Dec,
}

/// A sale in rupees for an Indian resident: cost at the rate on the vest or
/// purchase date, proceeds at the rate on the sale date.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct IndiaSale {
    #[serde(serialize_with = "minor_opt")]
    pub cost: Option<i64>,
    #[serde(serialize_with = "minor_opt")]
    pub proceeds: Option<i64>,
    #[serde(serialize_with = "minor_opt")]
    pub gain: Option<i64>,
    /// More than 24 months.
    pub long_term: bool,
}

/// Minor units as major units, for JSON.
fn minor<S: serde::Serializer>(v: &i64, s: S) -> std::result::Result<S::Ok, S::Error> {
    s.serialize_f64(*v as f64 / 100.0)
}

fn minor_opt<S: serde::Serializer>(v: &Option<i64>, s: S) -> std::result::Result<S::Ok, S::Error> {
    match v {
        Some(v) => minor(v, s),
        None => s.serialize_none(),
    }
}

/// The ledger worked through: every lot, every sale with its basis.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Book {
    pub lots: Vec<Acquired>,
    pub realized: Vec<Realized>,
    pub notes: Vec<String>,
}

/// Work through `ledger` under `residence`'s rules. `rates` gives the
/// reference rupee rate on a day (India only; events with their own rate
/// use it).
pub fn book(ledger: &Ledger, residence: Residence, rates: Rates) -> Book {
    let mut b = Book::default();
    let mut vests: Vec<(&Entry, &parse::Vest)> = Vec::new();
    for e in &ledger.entries {
        match &e.event {
            Event::Vest(v) => {
                vests.push((e, v));
                if v.net.is_positive() {
                    b.lots.push(Acquired {
                        symbol: v.symbol.clone(),
                        account: e.account.clone(),
                        plan: Plan::Rsu,
                        date: v.date,
                        grant_id: v.grant_id.clone(),
                        shares: v.net,
                        remaining: v.net,
                        fmv: v.fmv,
                        espp: None,
                        currency: v.currency.clone(),
                        inr_rate: v.inr_rate,
                        implied: false,
                    });
                }
            }
            Event::Purchase(p) if p.net.is_positive() => b.lots.push(Acquired {
                symbol: p.symbol.clone(),
                account: e.account.clone(),
                plan: Plan::Espp,
                date: p.date,
                grant_id: p.grant_id.clone(),
                shares: p.net,
                remaining: p.net,
                fmv: p.fmv,
                espp: Some(EsppInfo {
                    offering_date: p.offering_date,
                    price: p.price,
                    offering_fmv: p.offering_fmv,
                    grant_price: grant_price(p.grant_price, p.offering_fmv, p.discount_pct),
                }),
                currency: p.currency.clone(),
                inr_rate: p.inr_rate,
                implied: false,
            }),
            _ => {}
        }
    }
    b.lots
        .sort_by(|a, c| (a.date, &a.symbol).cmp(&(c.date, &c.symbol)));

    let mut sales: Vec<(&Entry, &parse::Sale)> = ledger
        .entries
        .iter()
        .filter_map(|e| match &e.event {
            Event::Sale(s) => Some((e, s)),
            _ => None,
        })
        .collect();
    sales.sort_by_key(|(_, s)| s.date);

    for (entry, sale) in &sales {
        if sale.sell_to_cover {
            // The withheld shares never reached the account: nothing to
            // take from a lot. The vest says what they were worth.
            let fmv = sale.vest_fmv.or(sale.purchase_fmv).or_else(|| {
                let at = sale.acquired.unwrap_or(sale.date);
                vests
                    .iter()
                    .find(|(_, v)| v.symbol == sale.symbol && v.date == at)
                    .map(|(_, v)| v.fmv)
            });
            let r = realize(
                entry,
                sale,
                sale.shares,
                None,
                fmv,
                residence,
                rates,
                &b.lots,
            );
            b.realized.push(r);
            continue;
        }
        let mut left = sale.shares;
        // Lots this sale can come from: same symbol (and plan, and
        // acquisition date when the row has one), its own account first.
        let mut order: Vec<usize> = (0..b.lots.len())
            .filter(|&i| {
                let l = &b.lots[i];
                l.symbol == sale.symbol
                    && l.date <= sale.date
                    && sale.plan.is_none_or(|p| p == l.plan)
                    && sale.acquired.is_none_or(|a| a == l.date)
            })
            .collect();
        order.sort_by_key(|&i| (b.lots[i].account != entry.account, b.lots[i].date));
        for i in order {
            if !left.is_positive() {
                break;
            }
            let take = left.min(b.lots[i].remaining);
            if !take.is_positive() {
                continue;
            }
            b.lots[i].remaining = Dec(b.lots[i].remaining.0 - take.0);
            left = Dec(left.0 - take.0);
            let fmv = Some(b.lots[i].fmv);
            let r = realize(entry, sale, take, Some(i), fmv, residence, rates, &b.lots);
            b.realized.push(r);
        }
        if left.is_positive() {
            // Not in the ledger's lots: the sale row may say what the lot was.
            match implied_lot(entry, sale, left) {
                Some(lot) => {
                    b.lots.push(lot);
                    let i = b.lots.len() - 1;
                    let fmv = Some(b.lots[i].fmv);
                    let r = realize(entry, sale, left, Some(i), fmv, residence, rates, &b.lots);
                    b.realized.push(r);
                }
                None => {
                    let mut r = realize(entry, sale, left, None, None, residence, rates, &b.lots);
                    r.note = Some(format!(
                        "{left} share(s) sold have no vest or purchase in the ledger and the row has no basis: import the vest history"
                    ));
                    b.realized.push(r);
                }
            }
        }
    }

    // Sell-to-cover at vest recorded on the vest itself (Schwab) and not as
    // a sale row of its own.
    for (entry, v) in &vests {
        let Some(price) = v.cover_price else { continue };
        if !v.withheld.is_positive()
            || sales.iter().any(|(_, s)| {
                s.sell_to_cover && s.symbol == v.symbol && s.acquired.unwrap_or(s.date) == v.date
            })
        {
            continue;
        }
        let sale = parse::Sale {
            symbol: v.symbol.clone(),
            plan: Some(Plan::Rsu),
            date: v.date,
            shares: v.withheld,
            price,
            fees: None,
            acquired: Some(v.date),
            reported_basis: None,
            sell_to_cover: true,
            vest_fmv: Some(v.fmv),
            purchase_price: None,
            purchase_fmv: None,
            offering_date: None,
            offering_fmv: None,
            discount_pct: None,
            grant_price: None,
            grant_id: v.grant_id.clone(),
            currency: v.currency.clone(),
            inr_rate: v.inr_rate,
        };
        let r = realize(
            entry,
            &sale,
            v.withheld,
            None,
            Some(v.fmv),
            residence,
            rates,
            &b.lots,
        );
        b.realized.push(r);
    }
    b.realized
        .sort_by(|a, c| (a.sold, &a.symbol).cmp(&(c.sold, &c.symbol)));
    b
}

/// A lot made from a sale row that says what the shares were (an E*TRADE
/// Gains & Losses file imported without the Benefit History).
fn implied_lot(entry: &Entry, sale: &parse::Sale, shares: Dec) -> Option<Acquired> {
    let date = sale.acquired?;
    let (plan, fmv, espp) = match sale.plan {
        Some(Plan::Espp) => (
            Plan::Espp,
            sale.purchase_fmv?,
            Some(EsppInfo {
                offering_date: sale.offering_date,
                price: sale.purchase_price?,
                offering_fmv: sale.offering_fmv,
                grant_price: grant_price(sale.grant_price, sale.offering_fmv, sale.discount_pct),
            }),
        ),
        _ => (Plan::Rsu, sale.vest_fmv?, None),
    };
    fmv.is_positive().then(|| Acquired {
        symbol: sale.symbol.clone(),
        account: entry.account.clone(),
        plan,
        date,
        grant_id: sale.grant_id.clone(),
        shares,
        remaining: Dec::ZERO,
        fmv,
        espp,
        currency: sale.currency.clone(),
        inr_rate: None,
        implied: true,
    })
}

/// The sale of `shares` (from lot `lot`, worth `fmv` each at acquisition).
#[allow(clippy::too_many_arguments)]
fn realize(
    entry: &Entry,
    sale: &parse::Sale,
    shares: Dec,
    lot: Option<usize>,
    fmv: Option<Dec>,
    residence: Residence,
    rates: Rates,
    lots: &[Acquired],
) -> Realized {
    let l = lot.and_then(|i| lots.get(i));
    let acquired = l.map(|l| l.date).or(sale.acquired);
    let plan = l.map(|l| l.plan).or(sale.plan);
    let proceeds = shares.times_minor(sale.price).unwrap_or(0);
    // Fees in proportion to the shares taken from this lot.
    let fees = sale
        .fees
        .and_then(|f| f.mul(shares)?.div(sale.shares)?.to_minor())
        .unwrap_or(0);
    let fmv_basis = fmv.and_then(|f| shares.times_minor(f));
    let espp = l
        .and_then(Acquired::espp_lot)
        .filter(|_| plan == Some(Plan::Espp));
    let (basis, ordinary_income, disposition) = match (residence, espp) {
        (Residence::Us, Some(e)) if !sale.sell_to_cover => {
            let s = espp_split(&e, shares, sale.date, proceeds);
            (s.basis, s.ordinary_income, Some(s.disposition))
        }
        _ => (fmv_basis, None, None),
    };
    let gain = basis.map(|b| proceeds - fees - b);
    let long_term = acquired.map(|a| is_long_term(a, sale.date, residence.long_term_months()));
    let reported_basis = sale.reported_basis.and_then(|b| shares.times_minor(b));
    let basis_flag = match (reported_basis, basis) {
        (Some(rep), Some(adj)) if rep + 100 < adj => Some(format!(
            "Form 1099-B basis {} is below the adjusted basis {}: adjust it on Form 8949 (code B), or {} already taxed as wages is taxed again",
            money(rep, &sale.currency),
            money(adj, &sale.currency),
            money(adj - rep, &sale.currency)
        )),
        _ => None,
    };
    let india = (residence == Residence::India).then(|| {
        let currency = &sale.currency;
        let acq_rate =
            acquired.and_then(|a| rate_for(l.and_then(|l| l.inr_rate), currency, a, rates).0);
        let sale_rate = rate_for(sale.inr_rate, currency, sale.date, rates).0;
        let cost = fmv
            .and_then(|f| shares.mul(f))
            .and_then(|v| to_paise(Some(v), acq_rate));
        let gross = shares.mul(sale.price);
        let net = gross.and_then(|g| {
            g.checked_sub(
                sale.fees
                    .and_then(|f| f.mul(shares)?.div(sale.shares))
                    .unwrap_or(Dec::ZERO),
            )
        });
        let proceeds_inr = to_paise(net, sale_rate);
        IndiaSale {
            cost,
            proceeds: proceeds_inr,
            gain: proceeds_inr.zip(cost).map(|(p, c)| p - c),
            long_term: acquired.is_some_and(|a| is_long_term(a, sale.date, INDIA_LONG_TERM_MONTHS)),
        }
    });
    let note = match (residence, plan, &disposition) {
        (_, _, _) if basis.is_none() && fmv.is_none() => {
            Some("no FMV at vest or purchase for these shares: basis unknown".to_string())
        }
        (Residence::Us, Some(Plan::Espp), Some(Disposition::Unknown)) => Some(
            "held over a year but the offering date is unknown: qualifying or not can't be told".into(),
        ),
        (Residence::Us, Some(Plan::Espp), Some(Disposition::Qualifying)) if ordinary_income.is_none() => {
            Some("qualifying, but the offering-date FMV and discount (Form 3922 boxes 3 and 8) are missing".into())
        }
        _ => None,
    };
    Realized {
        symbol: sale.symbol.clone(),
        account: entry.account.clone(),
        plan,
        sold: sale.date,
        acquired,
        shares,
        sell_to_cover: sale.sell_to_cover,
        currency: sale.currency.clone(),
        proceeds,
        fees,
        basis,
        ordinary_income,
        gain,
        long_term,
        disposition,
        reported_basis,
        basis_flag,
        india,
        note,
        lot,
        price: sale.price,
    }
}

/// `minor` units of `currency` as text: `$1,234.56`, `₹1,234.56`.
pub fn money(minor: i64, currency: &str) -> String {
    crate::display::format_price(minor as f64 / 100.0, Some(currency))
}

// ── The report ──

/// A grant and how much of it has vested.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GrantRow {
    pub symbol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grant_id: Option<String>,
    pub plan: Plan,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<NaiveDate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub granted: Option<Dec>,
    pub vested: Dec,
    /// Scheduled after today.
    pub unvested: Dec,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_vest: Option<NaiveDate>,
}

/// A vest still to come.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Upcoming {
    pub symbol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grant_id: Option<String>,
    pub date: NaiveDate,
    pub shares: Dec,
    pub days: i64,
}

/// An RSU vest and the income it was taxed on.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct VestRow {
    pub symbol: String,
    pub date: NaiveDate,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grant_id: Option<String>,
    pub shares: Dec,
    pub withheld: Dec,
    pub net: Dec,
    pub fmv: Dec,
    pub currency: String,
    /// Shares × FMV: wages at vest (US W-2), the perquisite in India.
    #[serde(serialize_with = "minor_opt")]
    pub income: Option<i64>,
    /// India: the perquisite (and the cost of the shares) in rupees.
    #[serde(serialize_with = "minor_opt", skip_serializing_if = "Option::is_none")]
    pub income_inr: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate: Option<Dec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_source: Option<RateSource>,
}

/// An ESPP purchase, its discount and when its shares qualify.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PurchaseRow {
    pub symbol: String,
    pub date: NaiveDate,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offering_date: Option<NaiveDate>,
    pub shares: Dec,
    pub price: Dec,
    pub fmv: Dec,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offering_fmv: Option<Dec>,
    pub currency: String,
    /// (FMV − price) × shares: the discount, ordinary income on a
    /// disqualifying disposition; the perquisite in India.
    #[serde(serialize_with = "minor_opt")]
    pub discount: Option<i64>,
    #[serde(serialize_with = "minor_opt", skip_serializing_if = "Option::is_none")]
    pub discount_inr: Option<i64>,
    /// US: the first day a sale is a qualifying disposition.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub qualifies_from: Option<NaiveDate>,
}

/// Shares still held, with their basis and the dates that change their tax.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HoldingRow {
    pub symbol: String,
    pub account: String,
    pub plan: Plan,
    pub acquired: NaiveDate,
    pub shares: Dec,
    pub basis_per_share: Dec,
    pub currency: String,
    #[serde(serialize_with = "minor_opt")]
    pub basis: Option<i64>,
    /// India: cost of acquisition in rupees.
    #[serde(serialize_with = "minor_opt", skip_serializing_if = "Option::is_none")]
    pub basis_inr: Option<i64>,
    /// The first day a sale is long-term (12 months; 24 in India).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub long_term_from: Option<NaiveDate>,
    /// US ESPP: the first day a sale is a qualifying disposition.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub qualifies_from: Option<NaiveDate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub days_to_qualify: Option<i64>,
}

/// Employer stock against the portfolio and net worth.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Concentration {
    pub symbol: String,
    pub currency: String,
    /// Vested shares held, in `currency`.
    pub value: f64,
    pub portfolio_value: f64,
    pub pct_of_portfolio: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net_worth: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pct_of_net_worth: Option<f64>,
    /// Shares still to vest, at today's price.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unvested_value: Option<f64>,
    /// Vested plus unvested over net worth (else the portfolio) plus
    /// unvested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pct_with_unvested: Option<f64>,
    pub warn_pct: f64,
    pub high_pct: f64,
    pub level: Level,
    /// Valued at cost: no price was available.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub at_cost: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Ok,
    Warn,
    High,
}

fn pct(part: f64, whole: f64) -> Option<f64> {
    (whole > 0.0 && part.is_finite()).then(|| part / whole * 100.0)
}

/// Employer stock worth `value` in a portfolio worth `portfolio_value`
/// (and a net worth of `net_worth`), plus `unvested_value` still to vest.
/// The level is the highest share against `warn_pct` and `high_pct`.
#[allow(clippy::too_many_arguments)]
pub fn concentration(
    symbol: &str,
    currency: &str,
    value: f64,
    portfolio_value: f64,
    net_worth: Option<f64>,
    unvested_value: Option<f64>,
    (warn_pct, high_pct): (f64, f64),
    at_cost: bool,
) -> Concentration {
    let of_portfolio = pct(value, portfolio_value).unwrap_or(0.0);
    let of_net_worth = net_worth.and_then(|n| pct(value, n));
    let with_unvested = unvested_value.filter(|u| *u > 0.0).and_then(|u| {
        let base = net_worth.filter(|n| *n > 0.0).unwrap_or(portfolio_value);
        pct(value + u, base + u)
    });
    let top = [Some(of_portfolio), of_net_worth, with_unvested]
        .into_iter()
        .flatten()
        .fold(0.0, f64::max);
    let level = if top >= high_pct {
        Level::High
    } else if top >= warn_pct {
        Level::Warn
    } else {
        Level::Ok
    };
    Concentration {
        symbol: symbol.to_string(),
        currency: currency.to_string(),
        value,
        portfolio_value,
        pct_of_portfolio: of_portfolio,
        net_worth,
        pct_of_net_worth: of_net_worth,
        unvested_value,
        pct_with_unvested: with_unvested,
        warn_pct,
        high_pct,
        level,
        at_cost,
    }
}

impl Concentration {
    /// One line on the finding, without advice.
    pub fn sentence(&self) -> String {
        let mut parts = vec![format!(
            "{} is {:.1}% of the portfolio",
            self.symbol, self.pct_of_portfolio
        )];
        if let Some(n) = self.pct_of_net_worth {
            parts.push(format!("{n:.1}% of net worth"));
        }
        if let Some(u) = self.pct_with_unvested {
            parts.push(format!("{u:.1}% counting unvested shares"));
        }
        let mut s = parts.join(", ");
        match self.level {
            Level::High => s.push_str(&format!(
                " — above the {:.0}% high-concentration line: your pay and these shares depend on one company",
                self.high_pct
            )),
            Level::Warn => s.push_str(&format!(" — above the {:.0}% line", self.warn_pct)),
            Level::Ok => {}
        }
        s.push('.');
        s
    }
}

/// `stockwise equity-comp --json`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Report {
    pub residence: Residence,
    pub as_of: NaiveDate,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub employer: Option<String>,
    pub grants: Vec<GrantRow>,
    pub upcoming: Vec<Upcoming>,
    pub vests: Vec<VestRow>,
    pub purchases: Vec<PurchaseRow>,
    pub holdings: Vec<HoldingRow>,
    pub realized: Vec<Realized>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub concentration: Option<Concentration>,
    pub notes: Vec<String>,
    pub disclaimer: &'static str,
}

/// The report for `ledger` on `today` (concentration is added by the
/// caller, which has the prices).
pub fn report(ledger: &Ledger, residence: Residence, today: NaiveDate, rates: Rates) -> Report {
    let b = book(ledger, residence, rates);
    let india = residence == Residence::India;

    let mut vests = Vec::new();
    let mut purchases = Vec::new();
    let mut grants: BTreeMap<(String, Option<String>), GrantRow> = BTreeMap::new();
    let mut upcoming = Vec::new();
    let grant_row = |symbol: &str, id: &Option<String>, plan: Plan| GrantRow {
        symbol: symbol.to_string(),
        grant_id: id.clone(),
        plan,
        date: None,
        granted: None,
        vested: Dec::ZERO,
        unvested: Dec::ZERO,
        next_vest: None,
    };
    for e in &ledger.entries {
        match &e.event {
            Event::Grant(g) => {
                let row = grants
                    .entry((g.symbol.clone(), g.grant_id.clone()))
                    .or_insert_with(|| grant_row(&g.symbol, &g.grant_id, g.plan));
                row.plan = g.plan;
                row.date = g.date.or(row.date);
                row.granted = Some(g.shares);
            }
            Event::Vest(v) => {
                let (rate, source) = if india {
                    rate_for(v.inr_rate, &v.currency, v.date, rates)
                } else {
                    (None, None)
                };
                vests.push(VestRow {
                    symbol: v.symbol.clone(),
                    date: v.date,
                    grant_id: v.grant_id.clone(),
                    shares: v.shares,
                    withheld: v.withheld,
                    net: v.net,
                    fmv: v.fmv,
                    currency: v.currency.clone(),
                    income: v.shares.times_minor(v.fmv),
                    income_inr: to_paise(v.shares.mul(v.fmv), rate),
                    rate,
                    rate_source: source,
                });
                if v.grant_id.is_some() {
                    let row = grants
                        .entry((v.symbol.clone(), v.grant_id.clone()))
                        .or_insert_with(|| grant_row(&v.symbol, &v.grant_id, Plan::Rsu));
                    row.vested = Dec(row.vested.0 + v.shares.0);
                }
            }
            Event::Purchase(p) => {
                let rate = if india {
                    rate_for(p.inr_rate, &p.currency, p.date, rates).0
                } else {
                    None
                };
                let discount = p.fmv.checked_sub(p.price);
                purchases.push(PurchaseRow {
                    symbol: p.symbol.clone(),
                    date: p.date,
                    offering_date: p.offering_date,
                    shares: p.shares,
                    price: p.price,
                    fmv: p.fmv,
                    offering_fmv: p.offering_fmv,
                    currency: p.currency.clone(),
                    discount: discount.and_then(|d| p.shares.times_minor(d)),
                    discount_inr: to_paise(discount.and_then(|d| p.shares.mul(d)), rate),
                    qualifies_from: (residence == Residence::Us)
                        .then(|| qualifies_from(p.offering_date?, p.date))
                        .flatten(),
                });
            }
            Event::Scheduled(s) if s.date > today => {
                upcoming.push(Upcoming {
                    symbol: s.symbol.clone(),
                    grant_id: s.grant_id.clone(),
                    date: s.date,
                    shares: s.shares,
                    days: (s.date - today).num_days(),
                });
                let row = grants
                    .entry((s.symbol.clone(), s.grant_id.clone()))
                    .or_insert_with(|| grant_row(&s.symbol, &s.grant_id, Plan::Rsu));
                row.unvested = Dec(row.unvested.0 + s.shares.0);
                row.next_vest = Some(row.next_vest.map_or(s.date, |d| d.min(s.date)));
            }
            _ => {}
        }
    }
    vests.sort_by(|a, b| (a.date, &a.symbol).cmp(&(b.date, &b.symbol)));
    purchases.sort_by(|a, b| (a.date, &a.symbol).cmp(&(b.date, &b.symbol)));
    upcoming.sort_by(|a, b| (a.date, &a.symbol).cmp(&(b.date, &b.symbol)));

    let holdings: Vec<HoldingRow> = b
        .lots
        .iter()
        .filter(|l| l.remaining.is_positive())
        .map(|l| {
            let qualifies = (residence == Residence::Us)
                .then(|| qualifies_from(l.espp?.offering_date?, l.date))
                .flatten();
            let rate = if india {
                rate_for(l.inr_rate, &l.currency, l.date, rates).0
            } else {
                None
            };
            HoldingRow {
                symbol: l.symbol.clone(),
                account: l.account.clone(),
                plan: l.plan,
                acquired: l.date,
                shares: l.remaining,
                basis_per_share: l.fmv,
                currency: l.currency.clone(),
                basis: l.remaining.times_minor(l.fmv),
                basis_inr: to_paise(l.remaining.mul(l.fmv), rate),
                long_term_from: l
                    .date
                    .checked_add_months(Months::new(residence.long_term_months()))
                    .and_then(|d| d.succ_opt()),
                qualifies_from: qualifies,
                days_to_qualify: qualifies.map(|q| (q - today).num_days()).filter(|d| *d > 0),
            }
        })
        .collect();

    let mut notes = b.notes;
    if residence == Residence::Us && b.realized.iter().any(|r| r.plan == Some(Plan::Espp)) {
        notes.push(
            "Form 1099-B usually reports only the price paid as the basis of ESPP shares: use the adjusted basis here, which adds the ordinary income on your W-2.".into(),
        );
    }
    if b.realized.iter().any(|r| r.basis_flag.is_some()) {
        notes.push(
            "Flagged sales have a broker-reported basis under the adjusted basis: report the difference as an adjustment on Form 8949 (code B).".into(),
        );
    }
    if india {
        notes.push(format!(
            "India: cost of acquisition = FMV on the vest or purchase date in rupees (Sec. 49(2AA)); long-term after {INDIA_LONG_TERM_MONTHS} months (not listed in India). Rupee rates come from the file (the employer's rate) or else the ECB reference rate, which is close to but not the SBI TT buying rate the rules ask for."
        ));
        if vests.iter().any(|v| v.rate.is_none())
            || purchases.iter().any(|p| p.discount_inr.is_none())
        {
            notes.push(
                "Some rupee figures are missing (no rate for the day): add an inr_rate column from your payslip, or run without --offline.".into(),
            );
        }
    }
    if residence == Residence::Other {
        notes.push(
            "Your tax residence has no equity-compensation rules here: basis is the FMV at vest or purchase, and US ESPP disposition rules are not applied. Set `stockwise profile set --residence us` (or `in`) if one applies.".into(),
        );
    }

    let mut grants: Vec<GrantRow> = grants.into_values().collect();
    grants.sort_by(|a, b| (&a.symbol, a.date, &a.grant_id).cmp(&(&b.symbol, b.date, &b.grant_id)));
    Report {
        residence,
        as_of: today,
        employer: ledger.employer_symbol(),
        grants,
        upcoming,
        vests,
        purchases,
        holdings,
        realized: b.realized,
        concentration: None,
        notes,
        disclaimer: DISCLAIMER,
    }
}

// ── Grants entered by hand ──

/// The vests of a grant of `shares` vesting every `every` months over
/// `months` months from `start`, with a `cliff` (months) before the first:
/// equal parts in whole shares (the last takes the remainder); the parts
/// up to the cliff vest together on it.
pub fn schedule(
    shares: Dec,
    start: NaiveDate,
    months: u32,
    every: u32,
    cliff: u32,
) -> Result<Vec<(NaiveDate, Dec)>> {
    if every == 0 || months == 0 || !months.is_multiple_of(every) {
        bail!("--months ({months}) must be a positive multiple of --every ({every})");
    }
    if cliff > months {
        bail!("--cliff ({cliff}) is longer than the grant ({months} months)");
    }
    let n = i64::from(months / every);
    let whole = shares.0 / parse::SCALE;
    let per = whole / n;
    if per == 0 {
        bail!("{shares} shares over {n} vests is less than one share each");
    }
    let mut out: Vec<(NaiveDate, Dec)> = Vec::new();
    let mut carried = Dec::ZERO;
    for k in 1..=n {
        let at = (k as u32) * every;
        let date = start
            .checked_add_months(Months::new(at))
            .ok_or_else(|| anyhow::anyhow!("vest date out of range"))?;
        let part = if k == n {
            Dec(shares.0 - Dec::units(per).0 * (n - 1))
        } else {
            Dec::units(per)
        };
        carried = Dec(carried.0 + part.0);
        if at < cliff {
            continue;
        }
        out.push((date, carried));
        carried = Dec::ZERO;
    }
    Ok(out)
}

// ── Portfolio lots ──

/// What syncing the ledger into the portfolio did for one holding.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Synced {
    pub symbol: String,
    pub account: String,
    pub lots: usize,
    /// Shares left in the account's lots.
    pub shares: f64,
    pub sales: usize,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SyncOutcome {
    pub synced: Vec<Synced>,
    /// Holdings left alone, and why.
    pub skipped: Vec<String>,
}

fn ymd(d: NaiveDate) -> String {
    d.format("%Y-%m-%d").to_string()
}

/// Rebuild the portfolio lots and sales that come from the ledger: a lot
/// per vest or purchase (the net shares deposited, FMV basis, the vest or
/// purchase date, the account), then the sales taken from those lots. Sales
/// to cover tax at vest are not portfolio sales: those shares never reached
/// the account. A US ESPP sale records its adjusted basis. In India each
/// lot carries its rupee rate (for Schedule FA and the cost in rupees).
///
/// Lots of the same symbol and account from elsewhere (entered by hand,
/// another import) leave that holding alone unless `replace`. Running it
/// again gives the same portfolio.
pub fn sync_portfolio(
    p: &mut crate::portfolio::Portfolio,
    b: &Book,
    residence: Residence,
    rates: Rates,
    replace: bool,
) -> SyncOutcome {
    use crate::portfolio::Lot;
    let mut out = SyncOutcome::default();
    let mut groups: Vec<(String, String)> = b
        .lots
        .iter()
        .map(|l| (l.symbol.to_uppercase(), l.account.clone()))
        .collect();
    groups.sort();
    groups.dedup();
    for (sym, account) in groups {
        let mine = |l: &Lot| l.account_key() == Some(account.as_str());
        let elsewhere = p.holding(&sym).map_or(0, |h| {
            h.lots
                .iter()
                .filter(|l| mine(l) && l.source != SOURCE)
                .count()
        });
        if elsewhere > 0 && !replace {
            out.skipped.push(format!(
                "{sym} in account `{account}` has {elsewhere} lot(s) from elsewhere (entered by hand or another import): run again with --replace to rebuild them from these records, or import with --account NAME"
            ));
            continue;
        }
        let mut lots: Vec<Lot> = p
            .holding(&sym)
            .map(|h| h.lots.iter().filter(|l| !mine(l)).cloned().collect())
            .unwrap_or_default();
        let ours: Vec<&Acquired> = b
            .lots
            .iter()
            .filter(|l| l.symbol.to_uppercase() == sym && l.account == account)
            .collect();
        for a in &ours {
            let mut lot = Lot::new(a.shares.as_f64(), a.fmv.as_f64(), ymd(a.date), SOURCE);
            lot.account = Some(account.clone());
            if residence == Residence::India
                && let (Some(r), _) = rate_for(a.inr_rate, &a.currency, a.date, rates)
            {
                lot.fx_currency = Some("INR".into());
                lot.fx_rate = Some(r.as_f64());
            }
            lots.push(lot);
        }
        p.realized.retain(|s| {
            !(s.symbol == sym && s.source == SOURCE && s.account_key() == Some(account.as_str()))
        });
        p.replace_lots(&sym, lots);

        let mut sales = 0;
        for r in b.realized.iter().filter(|r| !r.sell_to_cover) {
            let Some(a) = r.lot.and_then(|i| b.lots.get(i)) else {
                continue;
            };
            if a.symbol.to_uppercase() != sym || a.account != account {
                continue;
            }
            let Some(h) = p.holding(&sym) else { break };
            let date = ymd(a.date);
            let Some(n) = h.lots.iter().position(|l| {
                l.source == SOURCE
                    && l.account.as_deref() == Some(account.as_str())
                    && l.date == date
                    && (l.price - a.fmv.as_f64()).abs() < 1e-9
                    && l.qty > 1e-9
            }) else {
                continue;
            };
            let qty = r.shares.as_f64().min(h.lots[n].qty);
            match p.sell_specific(&sym, qty, r.price.as_f64(), &ymd(r.sold), SOURCE, &[n + 1]) {
                Ok(done) => {
                    let start = p.realized.len() - done.len();
                    for s in &mut p.realized[start..] {
                        if r.disposition.is_some()
                            && let Some(basis) = r.basis
                        {
                            s.buy_price = basis as f64 / 100.0 / r.shares.as_f64();
                        }
                        s.add_charges(r.fees as f64 / 100.0 * (s.qty / r.shares.as_f64()));
                    }
                    sales += done.len();
                }
                Err(e) => out
                    .skipped
                    .push(format!("{sym} sale of {} on {}: {e:#}", r.shares, r.sold)),
            }
        }
        let left: f64 = p.holding(&sym).map_or(0.0, |h| {
            h.lots.iter().filter(|l| mine(l)).map(|l| l.qty).sum()
        });
        out.synced.push(Synced {
            symbol: sym.clone(),
            account: account.clone(),
            lots: ours.len(),
            shares: left,
            sales,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use parse::{Format, Options, csv_table};

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    fn dec(s: &str) -> Dec {
        Dec::parse(s).unwrap()
    }

    fn no_rates(_: &str, _: NaiveDate) -> Option<Dec> {
        None
    }

    fn ledger_of(csv: &str) -> Ledger {
        let p = parse::parse(
            Format::Generic,
            &[csv_table("", csv)],
            &Options {
                today: d("2026-11-30"),
                symbol: None,
            },
        )
        .unwrap();
        assert!(p.rejected.is_empty(), "{:?}", p.rejected);
        let mut l = Ledger::default();
        l.merge(p.events, "generic", "equity-comp");
        l
    }

    /// IRS Publication 525, "Employee stock purchase plan", Examples 10
    /// and 11: 100 shares at a $20 option price granted when the stock was
    /// $22, bought 18 months later at $23, sold for $30.
    #[test]
    fn espp_pub_525_examples() {
        let lot = EsppLot {
            offering_date: Some(d("2022-01-10")),
            purchase_date: d("2023-07-10"),
            price: dec("20"),
            fmv: dec("23"),
            offering_fmv: Some(dec("22")),
            grant_price: Some(dec("20")),
        };
        let shares = dec("100");
        // Example 10: sold 13 months after purchase, held 31 months from the
        // grant: qualifying. Wages $200, basis $2,200, capital gain $800.
        let s = espp_split(&lot, shares, d("2024-08-12"), 300_000);
        assert_eq!(s.disposition, Disposition::Qualifying);
        assert_eq!(s.ordinary_income, Some(20_000));
        assert_eq!(s.basis, Some(220_000));
        assert_eq!(300_000 - s.basis.unwrap(), 80_000);
        // Example 11: sold 6 months after purchase: disqualifying. Wages
        // $300 (23 × 100 − 2,000), capital gain $700.
        let s = espp_split(&lot, shares, d("2024-01-10"), 300_000);
        assert_eq!(s.disposition, Disposition::Disqualifying);
        assert_eq!(s.ordinary_income, Some(30_000));
        assert_eq!(300_000 - s.basis.unwrap(), 70_000);
    }

    #[test]
    fn espp_qualifying_at_a_loss_has_no_ordinary_income() {
        // A 15% plan with lookback: offering FMV $50, purchase FMV $60,
        // paid $42.50. Sold qualifying at $40: no wages, a capital loss.
        let lot = EsppLot {
            offering_date: Some(d("2021-01-04")),
            purchase_date: d("2021-06-30"),
            price: dec("42.5"),
            fmv: dec("60"),
            offering_fmv: Some(dec("50")),
            grant_price: grant_price(None, Some(dec("50")), Some(dec("15"))),
        };
        assert_eq!(lot.grant_price, Some(dec("42.5")));
        let s = espp_split(&lot, dec("10"), d("2023-02-01"), 40_000);
        assert_eq!(s.disposition, Disposition::Qualifying);
        assert_eq!(s.ordinary_income, Some(0));
        assert_eq!(s.basis, Some(42_500));
        // Sold qualifying at $70: wages are the 15% discount at the
        // offering date ($7.50 a share), not the whole gain.
        let s = espp_split(&lot, dec("10"), d("2023-02-01"), 70_000);
        assert_eq!(s.ordinary_income, Some(7_500));
        assert_eq!(s.basis, Some(50_000));
        // The same shares sold early at a loss still owe wages on the
        // discount at purchase ($17.50 a share), and the loss is capital.
        let s = espp_split(&lot, dec("10"), d("2021-12-01"), 40_000);
        assert_eq!(s.disposition, Disposition::Disqualifying);
        assert_eq!(s.ordinary_income, Some(17_500));
        assert_eq!(40_000 - s.basis.unwrap(), -20_000);
    }

    #[test]
    fn qualifying_dates_need_both_periods() {
        let o = d("2022-01-01");
        let p = d("2023-06-30");
        assert_eq!(qualifies_from(o, p), Some(d("2024-07-01")));
        assert!(!is_qualifying(o, p, d("2024-06-30")));
        assert!(is_qualifying(o, p, d("2024-07-01")));
        // The 2-year period ends later than the 1-year one.
        assert_eq!(
            qualifies_from(d("2022-06-01"), d("2022-11-30")),
            Some(d("2024-06-02"))
        );
    }

    #[test]
    fn rsu_sell_to_cover_has_fmv_basis_and_a_tiny_gain() {
        // 100 shares vest at $150.25; 37 sold to cover at $150.10.
        let l = ledger_of(
            "type,symbol,date,shares,fmv,withheld,cover_price\n\
             vest,ACME,2025-03-15,100,150.25,37,150.10\n",
        );
        let b = book(&l, Residence::Us, &no_rates);
        assert_eq!(b.lots.len(), 1);
        assert_eq!(b.lots[0].shares, dec("63"));
        assert_eq!(b.lots[0].fmv, dec("150.25"));
        assert_eq!(b.realized.len(), 1);
        let r = &b.realized[0];
        assert!(r.sell_to_cover);
        assert_eq!(r.basis, Some(555_925)); // 37 × 150.25
        assert_eq!(r.proceeds, 555_370); // 37 × 150.10
        assert_eq!(r.gain, Some(-555));
        assert_eq!(r.long_term, Some(false));
    }

    #[test]
    fn zero_reported_basis_is_flagged_with_the_adjusted_basis() {
        let l = ledger_of(
            "type,symbol,date,shares,fmv,price,acquired,reported_basis\n\
             vest,ACME,2024-03-15,10,100,,,\n\
             sale,ACME,2025-04-01,10,,130,2024-03-15,0\n",
        );
        let b = book(&l, Residence::Us, &no_rates);
        let r = b.realized.iter().find(|r| !r.sell_to_cover).unwrap();
        assert_eq!(r.basis, Some(100_000));
        assert_eq!(r.gain, Some(30_000));
        assert_eq!(r.long_term, Some(true));
        let flag = r.basis_flag.as_deref().unwrap();
        assert!(flag.contains("$0") || flag.contains("0.00"), "{flag}");
        assert!(flag.contains("1,000"), "{flag}");
        assert_eq!(b.lots[0].remaining, Dec::ZERO);
    }

    #[test]
    fn india_cost_is_the_perquisite_value_in_rupees() {
        // 10 shares vest at $100 with the employer's rate ₹83.25: the
        // perquisite and the cost are ₹83,250.
        let l = ledger_of(
            "type,symbol,date,shares,fmv,price,inr_rate\n\
             vest,ACME,2023-01-16,10,100,,83.25\n\
             sale,ACME,2025-01-20,4,,120,\n",
        );
        let rep = report(&l, Residence::India, d("2026-11-30"), &|_, day| {
            (day == d("2025-01-20")).then(|| dec("86"))
        });
        assert_eq!(rep.vests[0].income_inr, Some(8_325_000));
        assert_eq!(rep.vests[0].rate_source, Some(RateSource::File));
        let r = &rep.realized[0];
        let india = r.india.as_ref().unwrap();
        // Cost 4 × 100 × 83.25 = ₹33,300; proceeds 4 × 120 × 86 = ₹41,280.
        assert_eq!(india.cost, Some(3_330_000));
        assert_eq!(india.proceeds, Some(4_128_000));
        assert_eq!(india.gain, Some(798_000));
        // Held just over 24 months: long-term for a foreign share in India.
        assert!(india.long_term);
        assert_eq!(rep.holdings[0].shares, dec("6"));
        assert_eq!(rep.holdings[0].basis_inr, Some(4_995_000));
    }

    #[test]
    fn importing_twice_changes_nothing() {
        let csv = "type,symbol,date,shares,fmv\nvest,ACME,2024-03-15,10,100\nvest,ACME,2024-03-15,10,100\n";
        let mut l = ledger_of(csv);
        assert_eq!(l.entries.len(), 2);
        let p = parse::parse(
            Format::Generic,
            &[csv_table("", csv)],
            &Options {
                today: d("2026-11-30"),
                symbol: None,
            },
        )
        .unwrap();
        let m = l.merge(p.events, "generic", "equity-comp");
        assert_eq!((m.added, m.already), (0, 2));
        assert_eq!(l.entries.len(), 2);
    }

    #[test]
    fn concentration_levels() {
        let thresholds = (10.0, 20.0);
        let c = concentration(
            "ACME", "USD", 5_000.0, 100_000.0, None, None, thresholds, false,
        );
        assert_eq!(c.level, Level::Ok);
        let c = concentration(
            "ACME", "USD", 15_000.0, 100_000.0, None, None, thresholds, false,
        );
        assert_eq!(c.level, Level::Warn);
        assert!(
            c.sentence().contains("15.0% of the portfolio"),
            "{}",
            c.sentence()
        );
        // 8% of the portfolio, but with $40,000 unvested it is 32% of
        // everything: high.
        let c = concentration(
            "ACME",
            "USD",
            8_000.0,
            100_000.0,
            None,
            Some(40_000.0),
            thresholds,
            false,
        );
        assert_eq!(c.level, Level::High);
        assert!((c.pct_with_unvested.unwrap() - 34.285_714).abs() < 1e-3);
        // Net worth counts when known.
        let c = concentration(
            "ACME",
            "USD",
            9_000.0,
            30_000.0,
            Some(300_000.0),
            None,
            (25.0, 40.0),
            false,
        );
        assert_eq!(c.level, Level::Warn);
        assert_eq!(c.pct_of_net_worth, Some(3.0));
    }

    #[test]
    fn grant_schedule_with_a_cliff() {
        let s = schedule(dec("400"), d("2025-01-01"), 48, 3, 12).unwrap();
        assert_eq!(s.len(), 13);
        assert_eq!(s[0], (d("2026-01-01"), dec("100")));
        assert_eq!(s[1], (d("2026-04-01"), dec("25")));
        assert_eq!(s.last().unwrap().0, d("2029-01-01"));
        let total: i64 = s.iter().map(|(_, q)| q.0).sum();
        assert_eq!(Dec(total), dec("400"));
        // A remainder goes on the last vest.
        let s = schedule(dec("10"), d("2025-01-01"), 12, 3, 0).unwrap();
        assert_eq!(
            s.iter().map(|(_, q)| q.to_string()).collect::<Vec<_>>(),
            ["2", "2", "2", "4"]
        );
        assert!(schedule(dec("10"), d("2025-01-01"), 10, 3, 0).is_err());
    }

    #[test]
    fn vested_net_shares_become_portfolio_lots_and_sales() {
        let l = ledger_of(
            "type,symbol,date,shares,fmv,withheld,price,acquired,offering_date,offering_fmv,discount_pct,plan\n\
             vest,ACME,2024-03-15,100,150,37,,,,,,\n\
             espp,ACME,2024-06-28,20,60,,51,,2024-01-02,60,15,\n\
             sale,ACME,2024-09-03,20,,,80,2024-06-28,,,,espp\n\
             sale,ACME,2025-04-01,13,,,170,2024-03-15,,,,rsu\n",
        );
        let b = book(&l, Residence::Us, &no_rates);
        let mut p = crate::portfolio::Portfolio::default();
        p.add_lot(
            "ACME",
            crate::portfolio::Lot::new(5.0, 10.0, "2020-01-01", "manual"),
        );
        let out = sync_portfolio(&mut p, &b, Residence::Us, &no_rates, false);
        assert!(out.skipped.is_empty(), "{:?}", out.skipped);
        let h = p.holding("ACME").unwrap();
        // The hand-entered lot (no account) stays; 63 − 13 RSU shares remain.
        assert!((h.shares - 55.0).abs() < 1e-9, "{:?}", h.lots);
        let rsu = h.lots.iter().find(|l| l.source == SOURCE).unwrap();
        assert_eq!((rsu.date.as_str(), rsu.price), ("2024-03-15", 150.0));
        assert_eq!(rsu.account.as_deref(), Some("equity-comp"));
        // The ESPP sale (disqualifying: held two months) records the
        // adjusted basis, FMV at purchase.
        let espp = p
            .realized
            .iter()
            .find(|s| s.buy_date == "2024-06-28")
            .unwrap();
        assert!((espp.buy_price - 60.0).abs() < 1e-9);
        assert_eq!(p.realized.len(), 2);
        // Again: the same portfolio.
        let before = p.clone();
        sync_portfolio(&mut p, &b, Residence::Us, &no_rates, false);
        assert_eq!(p.holdings.len(), before.holdings.len());
        assert_eq!(p.realized, before.realized);
        assert_eq!(
            p.holding("ACME").unwrap().lots,
            before.holding("ACME").unwrap().lots
        );

        // A lot from elsewhere in the same account stops the rebuild.
        let mut other = crate::portfolio::Lot::new(1.0, 1.0, "2023-01-01", "manual");
        other.account = Some("equity-comp".into());
        p.add_lot("ACME", other);
        let out = sync_portfolio(&mut p, &b, Residence::Us, &no_rates, false);
        assert_eq!(out.skipped.len(), 1, "{:?}", out.skipped);
        assert!(out.skipped[0].contains("--replace"));
        let out = sync_portfolio(&mut p, &b, Residence::Us, &no_rates, true);
        assert!(out.skipped.is_empty());
        assert!((p.holding("ACME").unwrap().shares - 55.0).abs() < 1e-9);
    }

    #[test]
    fn report_json_shape() {
        let l = ledger_of(
            "type,symbol,date,shares,fmv\nvest,ACME,2024-03-15,10,100\nscheduled,ACME,2027-03-15,10,\n",
        );
        let rep = report(&l, Residence::Us, d("2026-11-30"), &no_rates);
        let v = serde_json::to_value(&rep).unwrap();
        for k in [
            "residence",
            "as_of",
            "employer",
            "grants",
            "upcoming",
            "vests",
            "purchases",
            "holdings",
            "realized",
            "notes",
            "disclaimer",
        ] {
            assert!(v.get(k).is_some(), "{k} missing from {v}");
        }
        assert_eq!(v["employer"], "ACME");
        assert_eq!(v["vests"][0]["income"], 1000.0);
        assert_eq!(v["vests"][0]["shares"], "10");
        assert_eq!(v["upcoming"][0]["days"], 105);
        assert_eq!(v["holdings"][0]["long_term_from"], "2025-03-16");
    }

    #[test]
    fn a_sale_without_its_vest_uses_the_row_basis() {
        let l = ledger_of(
            "type,symbol,date,shares,fmv,price,acquired,plan\n\
             sale,ACME,2025-04-01,5,90,110,2024-01-02,rsu\n",
        );
        let b = book(&l, Residence::Us, &no_rates);
        assert_eq!(b.lots.len(), 1);
        assert!(b.lots[0].implied);
        assert_eq!(b.realized[0].basis, Some(45_000));
        assert_eq!(b.realized[0].gain, Some(10_000));
    }
}
