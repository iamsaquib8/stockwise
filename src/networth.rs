//! Net-worth ledger: the money outside the portfolio (bank cash, deposits,
//! retirement accounts, gold, property) and the loans against it, typed in
//! by hand and kept in `networth.json` next to `portfolio.json`.
//!
//! Every item is one [`Kind`] from the [`KINDS`] table, which groups it into
//! an [`AssetClass`], says whether it is liquid, which currency it is held in
//! and how a rate compounds by default. Adding a kind is adding a row.
//!
//! Amounts are integer minor units (paise, cents). Interest accrues in fixed
//! point (`i128`, a billionth of a minor unit) and is rounded to the minor
//! unit once, when an item is valued. Rates are kept in ten-thousandths of a
//! percent, so `7.1` and `7.25` are exact.
//!
//! Accrual conventions (see `docs/guide-networth.md`):
//! - `annual`, `half-yearly`, `quarterly`, `monthly`: whole periods from the
//!   start date compound at rate ÷ periods; a part period earns simple
//!   interest on actual days ÷ 365 (the Indian bank convention for FDs).
//! - `simple`: actual days ÷ 365 on the amount.
//! - `fy`: monthly interest on the balance, added to it each 31 March (PPF,
//!   EPF, VPF). A month earns interest when the balance is there by the
//!   kind's credit day (the 5th for PPF). Interest earned in completed months
//!   of the current financial year counts, though the account credits it on
//!   31 March.
//! - `payout`: interest is paid out (SGB coupons, payout FDs): the value
//!   stays at the amount.
//!
//! Nothing accrues after maturity; the item is flagged `matured`.

use anyhow::{Context, Result, bail};
use chrono::{Datelike, Months, NaiveDate};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::path::Path;

/// The ledger's file in the data directory.
pub const FILE: &str = "networth.json";

/// File format version.
pub const SCHEMA_VERSION: u32 = 1;

/// Largest amount accepted: 10¹⁵ in the major unit (10¹⁷ minor units).
const MAX_MINOR: i64 = 100_000_000_000_000_000;

/// Highest annual rate accepted, in percent.
const MAX_RATE_PERCENT: i64 = 50;

/// Fixed-point scale for accrual: a billionth of a minor unit.
const SCALE: i128 = 1_000_000_000;

/// Day count for part periods and simple interest (actual/365 fixed).
const DAYS_PER_YEAR: i128 = 365;

// ── Kinds ──

/// How the report groups items. `Listed` is the portfolio itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetClass {
    Listed,
    Cash,
    FixedIncome,
    Retirement,
    Gold,
    RealEstate,
    Other,
    Liability,
}

impl AssetClass {
    /// Asset classes in report order (liabilities are totalled apart).
    pub const ASSETS: [AssetClass; 7] = [
        AssetClass::Listed,
        AssetClass::Cash,
        AssetClass::FixedIncome,
        AssetClass::Retirement,
        AssetClass::Gold,
        AssetClass::RealEstate,
        AssetClass::Other,
    ];

    pub fn label(self) -> &'static str {
        match self {
            AssetClass::Listed => "Listed holdings",
            AssetClass::Cash => "Cash & bank",
            AssetClass::FixedIncome => "Fixed income",
            AssetClass::Retirement => "Retirement & tax-advantaged",
            AssetClass::Gold => "Gold",
            AssetClass::RealEstate => "Real estate",
            AssetClass::Other => "Other assets",
            AssetClass::Liability => "Liabilities",
        }
    }
}

/// How a rate turns into value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Compounding {
    /// Once a year from the start date
    #[value(alias = "yearly")]
    Annual,
    /// Every six months from the start date
    #[value(alias = "semi-annual", alias = "semiannual")]
    HalfYearly,
    /// Every three months from the start date (Indian bank FDs and RDs)
    Quarterly,
    /// Every month from the start date
    Monthly,
    /// No compounding: actual days ÷ 365 on the amount
    Simple,
    /// Monthly interest added to the balance each 31 March (PPF, EPF, VPF)
    #[value(name = "fy", alias = "financial-year")]
    #[serde(rename = "fy")]
    Fy,
    /// Interest is paid out, not added (SGB coupons, payout FDs)
    Payout,
}

impl Compounding {
    pub fn name(self) -> &'static str {
        match self {
            Compounding::Annual => "annual",
            Compounding::HalfYearly => "half-yearly",
            Compounding::Quarterly => "quarterly",
            Compounding::Monthly => "monthly",
            Compounding::Simple => "simple",
            Compounding::Fy => "fy",
            Compounding::Payout => "payout",
        }
    }

    /// How the rate applies, in words: "compounded quarterly".
    pub fn phrase(self) -> &'static str {
        match self {
            Compounding::Annual => "compounded yearly",
            Compounding::HalfYearly => "compounded half-yearly",
            Compounding::Quarterly => "compounded quarterly",
            Compounding::Monthly => "compounded monthly",
            Compounding::Simple => "simple interest",
            Compounding::Fy => "credited each 31 March",
            Compounding::Payout => "paid out",
        }
    }

    /// Compounding periods a year, for the periodic kinds.
    fn periods(self) -> Option<u32> {
        match self {
            Compounding::Annual => Some(1),
            Compounding::HalfYearly => Some(2),
            Compounding::Quarterly => Some(4),
            Compounding::Monthly => Some(12),
            _ => None,
        }
    }
}

/// Default maturity of a kind, from the start date.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Term {
    None,
    /// Whole years from the start date (SGB: 8).
    Years(u32),
    /// 1 April after this many financial years from the end of the start
    /// date's financial year (PPF: 15).
    FinancialYears(u32),
}

/// One row of the [`KINDS`] table.
#[derive(Debug)]
pub struct KindSpec {
    /// What is typed and stored (`fd`, `roth-ira`).
    pub key: &'static str,
    /// Other spellings accepted on the command line.
    pub aliases: &'static [&'static str],
    pub label: &'static str,
    pub class: AssetClass,
    /// Counts towards liquid net worth before maturity.
    pub liquid: bool,
    /// The currency of an account that exists in one country only.
    pub currency: Option<&'static str>,
    /// How a rate compounds unless `--compounding` says otherwise. `None`:
    /// the item is carried at its amount and takes no rate.
    pub accrual: Option<Compounding>,
    /// A rate the scheme itself fixes (SGB: 2.5%).
    pub rate: Option<Rate>,
    pub term: Term,
    /// For `fy` compounding: a month earns interest when the balance is in
    /// by this day of the month (PPF: the 5th).
    pub credit_day: u32,
    /// The amount is a monthly instalment (RD), not a balance.
    pub instalments: bool,
}

impl KindSpec {
    const fn new(key: &'static str, label: &'static str, class: AssetClass) -> Self {
        KindSpec {
            key,
            aliases: &[],
            label,
            class,
            liquid: false,
            currency: None,
            accrual: None,
            rate: None,
            term: Term::None,
            credit_day: 1,
            instalments: false,
        }
    }
    const fn aliases(mut self, aliases: &'static [&'static str]) -> Self {
        self.aliases = aliases;
        self
    }
    const fn liquid(mut self) -> Self {
        self.liquid = true;
        self
    }
    const fn currency(mut self, code: &'static str) -> Self {
        self.currency = Some(code);
        self
    }
    const fn accrues(mut self, how: Compounding) -> Self {
        self.accrual = Some(how);
        self
    }
    const fn rate(mut self, rate: Rate) -> Self {
        self.rate = Some(rate);
        self
    }
    const fn term(mut self, term: Term) -> Self {
        self.term = term;
        self
    }
    const fn credit_day(mut self, day: u32) -> Self {
        self.credit_day = day;
        self
    }
    const fn instalments(mut self) -> Self {
        self.instalments = true;
        self
    }

    pub fn is_liability(&self) -> bool {
        self.class == AssetClass::Liability
    }
}

use AssetClass as C;
use Compounding as K;

/// Every kind of ledger item. Liquid means money you can have within days at
/// a fair price: cash, short or marketable government paper, and wrappers
/// you can withdraw from freely. Deposits before maturity, locked retirement
/// accounts, gold you hold, property and other assets are not liquid.
pub static KINDS: &[KindSpec] = &[
    // Cash
    KindSpec::new("cash", "Cash", C::Cash)
        .liquid()
        .accrues(K::Monthly),
    KindSpec::new("bank", "Bank account", C::Cash)
        .aliases(&["savings", "savings-account", "current-account"])
        .liquid()
        .accrues(K::Quarterly),
    KindSpec::new("hysa", "High-yield savings", C::Cash)
        .aliases(&["high-yield-savings"])
        .liquid()
        .accrues(K::Monthly),
    KindSpec::new("money-market", "Money-market fund", C::Cash)
        .aliases(&["mmf", "money-market-fund", "liquid-fund"])
        .liquid()
        .accrues(K::Monthly),
    // Fixed income
    KindSpec::new("fd", "Fixed deposit", C::FixedIncome)
        .aliases(&["fixed-deposit", "term-deposit"])
        .accrues(K::Quarterly),
    KindSpec::new("rd", "Recurring deposit", C::FixedIncome)
        .aliases(&["recurring-deposit"])
        .accrues(K::Quarterly)
        .instalments(),
    KindSpec::new("cd", "Certificate of deposit", C::FixedIncome)
        .aliases(&["certificate-of-deposit"])
        .accrues(K::Monthly),
    KindSpec::new("t-bill", "Treasury bill", C::FixedIncome)
        .aliases(&["tbill", "treasury-bill"])
        .liquid()
        .accrues(K::Simple),
    KindSpec::new("i-bond", "US Series I savings bond", C::FixedIncome)
        .aliases(&["ibond", "i-bonds"])
        .currency("USD")
        .accrues(K::HalfYearly),
    KindSpec::new("gilt", "UK gilt", C::FixedIncome)
        .aliases(&["gilts"])
        .liquid()
        .currency("GBP")
        .accrues(K::Payout),
    KindSpec::new("nsi", "NS&I premium bonds", C::FixedIncome)
        .aliases(&["ns&i", "premium-bonds", "nsandi"])
        .liquid()
        .currency("GBP")
        .accrues(K::Payout),
    KindSpec::new("gic", "Guaranteed investment certificate", C::FixedIncome)
        .currency("CAD")
        .accrues(K::Annual),
    // An SGB's value follows the gold price, so it counts as gold.
    KindSpec::new("sgb", "Sovereign Gold Bond", C::Gold)
        .aliases(&["sovereign-gold-bond"])
        .currency("INR")
        .accrues(K::Payout)
        .rate(Rate(25_000))
        .term(Term::Years(8)),
    // Retirement and tax-advantaged accounts
    KindSpec::new("epf", "Employees' Provident Fund", C::Retirement)
        .aliases(&["pf"])
        .currency("INR")
        .accrues(K::Fy),
    KindSpec::new("vpf", "Voluntary Provident Fund", C::Retirement)
        .currency("INR")
        .accrues(K::Fy),
    KindSpec::new("ppf", "Public Provident Fund", C::Retirement)
        .currency("INR")
        .accrues(K::Fy)
        .credit_day(5)
        .term(Term::FinancialYears(15)),
    KindSpec::new("nps-tier1", "NPS Tier I", C::Retirement)
        .aliases(&["nps", "nps1", "nps-tier-1", "nps-tier-i"])
        .currency("INR")
        .accrues(K::Annual),
    KindSpec::new("nps-tier2", "NPS Tier II", C::Retirement)
        .aliases(&["nps2", "nps-tier-2", "nps-tier-ii"])
        .liquid()
        .currency("INR")
        .accrues(K::Annual),
    KindSpec::new("401k", "401(k)", C::Retirement)
        .aliases(&["traditional-401k"])
        .currency("USD")
        .accrues(K::Annual),
    KindSpec::new("roth-401k", "Roth 401(k)", C::Retirement)
        .currency("USD")
        .accrues(K::Annual),
    KindSpec::new("ira", "Traditional IRA", C::Retirement)
        .aliases(&["traditional-ira"])
        .currency("USD")
        .accrues(K::Annual),
    KindSpec::new("roth-ira", "Roth IRA", C::Retirement)
        .currency("USD")
        .accrues(K::Annual),
    KindSpec::new("hsa", "Health savings account", C::Retirement)
        .currency("USD")
        .accrues(K::Annual),
    KindSpec::new("isa", "ISA", C::Retirement)
        .aliases(&["stocks-and-shares-isa", "cash-isa"])
        .liquid()
        .currency("GBP")
        .accrues(K::Annual),
    KindSpec::new("lisa", "Lifetime ISA", C::Retirement)
        .currency("GBP")
        .accrues(K::Annual),
    KindSpec::new("sipp", "SIPP", C::Retirement)
        .currency("GBP")
        .accrues(K::Annual),
    KindSpec::new("workplace-pension", "Workplace pension", C::Retirement)
        .aliases(&["pension"])
        .accrues(K::Annual),
    KindSpec::new("rrsp", "RRSP", C::Retirement)
        .currency("CAD")
        .accrues(K::Annual),
    KindSpec::new("tfsa", "TFSA", C::Retirement)
        .liquid()
        .currency("CAD")
        .accrues(K::Annual),
    KindSpec::new("fhsa", "FHSA", C::Retirement)
        .currency("CAD")
        .accrues(K::Annual),
    KindSpec::new("super", "Superannuation", C::Retirement)
        .aliases(&["superannuation"])
        .currency("AUD")
        .accrues(K::Annual),
    KindSpec::new("cpf", "CPF", C::Retirement)
        .currency("SGD")
        .accrues(K::Annual),
    KindSpec::new("srs", "Supplementary Retirement Scheme", C::Retirement)
        .currency("SGD")
        .accrues(K::Annual),
    KindSpec::new("nisa", "NISA", C::Retirement)
        .liquid()
        .currency("JPY")
        .accrues(K::Annual),
    KindSpec::new("ideco", "iDeCo", C::Retirement)
        .currency("JPY")
        .accrues(K::Annual),
    // Real assets and the rest: carried at the amount you enter.
    KindSpec::new("gold-physical", "Physical gold", C::Gold).aliases(&[
        "gold",
        "jewellery",
        "jewelry",
    ]),
    KindSpec::new("real-estate", "Real estate", C::RealEstate)
        .aliases(&["property", "house", "land"]),
    KindSpec::new("other", "Other asset", C::Other),
    // Liabilities: carried at the balance you enter.
    KindSpec::new("mortgage", "Mortgage", C::Liability).aliases(&["home-loan"]),
    KindSpec::new("personal-loan", "Personal loan", C::Liability),
    KindSpec::new("education-loan", "Education loan", C::Liability).aliases(&["student-loan"]),
    KindSpec::new("car-loan", "Car loan", C::Liability).aliases(&["auto-loan", "vehicle-loan"]),
    KindSpec::new("margin", "Margin debt", C::Liability).aliases(&["margin-loan"]),
    KindSpec::new("credit-card", "Credit card", C::Liability).aliases(&["card"]),
    KindSpec::new("other-liability", "Other liability", C::Liability).aliases(&["loan", "debt"]),
];

/// A kind from [`KINDS`]; stored as its key.
#[derive(Clone, Copy)]
pub struct Kind(&'static KindSpec);

impl Kind {
    /// The kind `name` names: its key or an alias, in any case, with spaces,
    /// underscores and the brackets of `401(k)` ignored.
    pub fn find(name: &str) -> Option<Kind> {
        let key: String = name
            .trim()
            .to_ascii_lowercase()
            .chars()
            .filter(|c| !matches!(c, '(' | ')'))
            .map(|c| if c == '_' || c == ' ' { '-' } else { c })
            .collect();
        KINDS
            .iter()
            .find(|k| k.key == key || k.aliases.contains(&key.as_str()))
            .map(Kind)
    }

    pub fn spec(self) -> &'static KindSpec {
        self.0
    }

    pub fn key(self) -> &'static str {
        self.0.key
    }
}

impl std::fmt::Debug for Kind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0.key)
    }
}

impl PartialEq for Kind {
    fn eq(&self, other: &Self) -> bool {
        self.0.key == other.0.key
    }
}

impl Serialize for Kind {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(self.0.key)
    }
}

impl<'de> Deserialize<'de> for Kind {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let name = String::deserialize(d)?;
        Kind::find(&name).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "unknown kind `{name}` (written by a newer StockWise?)"
            ))
        })
    }
}

/// `--kind` / `networth add KIND`.
pub fn parse_kind(s: &str) -> Result<Kind, String> {
    Kind::find(s).ok_or_else(|| {
        format!("unknown kind `{s}`; `stockwise networth kinds` lists them (e.g. fd, ppf, epf, cash, 401k, isa, mortgage)")
    })
}

// ── Amounts, rates, dates ──

/// An annual rate in ten-thousandths of a percent: 7.1% is `Rate(71_000)`.
/// Stored in the ledger as a number of percent (`7.1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Rate(pub i64);

impl Rate {
    pub fn percent(self) -> f64 {
        self.0 as f64 / 10_000.0
    }

    pub fn is_zero(self) -> bool {
        self.0 == 0
    }
}

impl std::fmt::Display for Rate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let whole = self.0 / 10_000;
        let frac = format!("{:04}", self.0 % 10_000);
        let frac = frac.trim_end_matches('0');
        if frac.is_empty() {
            write!(f, "{whole}%")
        } else {
            write!(f, "{whole}.{frac}%")
        }
    }
}

impl Serialize for Rate {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_f64(self.percent())
    }
}

impl<'de> Deserialize<'de> for Rate {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let pct = f64::deserialize(d)?;
        if !pct.is_finite() || !(0.0..=MAX_RATE_PERCENT as f64).contains(&pct) {
            return Err(serde::de::Error::custom(format!(
                "rate {pct} is not a percentage from 0 to {MAX_RATE_PERCENT}"
            )));
        }
        Ok(Rate((pct * 10_000.0).round() as i64))
    }
}

/// `digits` (`"1,20,000.50"` without its unit) times 10^`exp`, rounded half
/// up to an integer. `None` when it is not a plain decimal or overflows.
fn scaled_decimal(digits: &str, exp: u32) -> Option<i128> {
    let (int, frac) = digits.split_once('.').unwrap_or((digits, ""));
    if (int.is_empty() && frac.is_empty())
        || !int.chars().all(|c| c.is_ascii_digit())
        || !frac.chars().all(|c| c.is_ascii_digit())
        || int.len() + frac.len() > 30
    {
        return None;
    }
    let mantissa: i128 = format!("{int}{frac}").parse().ok()?;
    let frac_len = frac.len() as u32;
    if exp >= frac_len {
        mantissa.checked_mul(10i128.checked_pow(exp - frac_len)?)
    } else {
        let div = 10i128.checked_pow(frac_len - exp)?;
        Some(div_round(mantissa, div))
    }
}

/// An amount as typed (`450000`, `4.5L`, `2cr`, `50k`, `1.2m`,
/// `1,20,000.50`, `₹2L`) in minor units, exactly. Must be above zero.
pub fn parse_amount(s: &str) -> Result<i64, String> {
    let err = || format!("`{s}` is not an amount: use e.g. 450000, 4.5L, 2cr, 50k or 1,20,000.50");
    let cleaned: String = s
        .trim()
        .trim_start_matches(['₹', '$', '£', '€', '¥'])
        .chars()
        .filter(|c| !matches!(c, ',' | '_' | ' '))
        .collect::<String>()
        .to_ascii_lowercase();
    let split = cleaned
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(cleaned.len());
    let (number, unit) = cleaned.split_at(split);
    let exp = match unit {
        "" => 0,
        "k" | "thousand" => 3,
        "l" | "lakh" | "lakhs" | "lac" | "lacs" => 5,
        "m" | "mn" | "million" => 6,
        "cr" | "crore" | "crores" => 7,
        "b" | "bn" | "billion" => 9,
        _ => return Err(err()),
    };
    let minor = scaled_decimal(number, exp + 2).ok_or_else(err)?;
    if minor <= 0 {
        return Err(format!("`{s}`: the amount must be above zero"));
    }
    if minor > MAX_MINOR as i128 {
        return Err(format!("`{s}` is too large"));
    }
    Ok(minor as i64)
}

/// An annual rate in percent (`7.1`, `7.25%`), from 0 to 50.
pub fn parse_rate(s: &str) -> Result<Rate, String> {
    let t = s.trim().trim_end_matches('%').trim();
    let e4 = scaled_decimal(t, 4)
        .ok_or_else(|| format!("`{s}` is not a rate: use a percentage such as 7.1"))?;
    if e4 > MAX_RATE_PERCENT as i128 * 10_000 {
        return Err(format!(
            "`{s}`: the rate must be a percentage from 0 to {MAX_RATE_PERCENT}"
        ));
    }
    Ok(Rate(e4 as i64))
}

/// A value to set, or (`none`) to clear, on `networth edit`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Setting<T>(pub Option<T>);

fn is_none_word(s: &str) -> bool {
    matches!(
        s.trim().to_ascii_lowercase().as_str(),
        "none" | "clear" | "-"
    )
}

/// `--rate` on `networth edit`: a rate, or `none`.
pub fn parse_rate_setting(s: &str) -> Result<Setting<Rate>, String> {
    if is_none_word(s) {
        Ok(Setting(None))
    } else {
        parse_rate(s).map(|r| Setting(Some(r)))
    }
}

/// A `YYYY-MM-DD` date (maturity, `--as-of`): any day.
pub fn parse_date(s: &str) -> Result<NaiveDate, String> {
    NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d")
        .map_err(|_| format!("`{s}` is not a date: use YYYY-MM-DD"))
}

/// `--start`: a `YYYY-MM-DD` date that is not in the future.
pub fn parse_start(s: &str) -> Result<NaiveDate, String> {
    let d = parse_date(s)?;
    if d > chrono::Local::now().date_naive() {
        return Err(format!(
            "`{s}` is in the future: --start is the date the amount is as of"
        ));
    }
    Ok(d)
}

/// `--maturity` on `networth edit`: a date, or `none`.
pub fn parse_date_setting(s: &str) -> Result<Setting<NaiveDate>, String> {
    if is_none_word(s) {
        Ok(Setting(None))
    } else {
        parse_date(s).map(|d| Setting(Some(d)))
    }
}

// ── The ledger ──

/// One line of the ledger.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub id: u32,
    pub name: String,
    pub kind: Kind,
    /// ISO code of the major unit (`INR`, `USD`).
    pub currency: String,
    /// The balance on `start`, in minor units. For an RD, the monthly
    /// instalment.
    pub amount_minor: i64,
    /// Annual rate in percent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_percent: Option<Rate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compounding: Option<Compounding>,
    /// The date the amount is as of; accrual starts here.
    pub start: NaiveDate,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maturity: Option<NaiveDate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

/// What `networth add` asks for; [`Item::new`] fills in the kind's defaults.
#[derive(Debug, Clone)]
pub struct NewItem {
    pub kind: Kind,
    pub name: String,
    pub amount_minor: i64,
    pub currency: Option<String>,
    pub rate: Option<Rate>,
    pub compounding: Option<Compounding>,
    pub start: NaiveDate,
    pub maturity: Option<NaiveDate>,
    pub notes: Option<String>,
}

/// The default maturity of `spec` for an item that starts on `start`.
pub fn default_maturity(spec: &KindSpec, start: NaiveDate) -> Option<NaiveDate> {
    match spec.term {
        Term::None => None,
        Term::Years(y) => start.checked_add_months(Months::new(12 * y)),
        Term::FinancialYears(y) => {
            let fy_end = if start.month() >= 4 {
                start.year() + 1
            } else {
                start.year()
            };
            NaiveDate::from_ymd_opt(fy_end + y as i32, 4, 1)
        }
    }
}

impl Item {
    /// A new item with id 0 (the ledger assigns one): the kind's currency
    /// (else `market_currency`), its fixed rate (SGB), its compounding when
    /// there is a rate, and its default maturity.
    pub fn new(new: NewItem, market_currency: &str) -> Result<Item> {
        let spec = new.kind.spec();
        let rate = new.rate.or(spec.rate);
        let item = Item {
            id: 0,
            name: new.name.trim().to_string(),
            kind: new.kind,
            currency: new
                .currency
                .or_else(|| spec.currency.map(str::to_string))
                .unwrap_or_else(|| market_currency.to_string())
                .to_ascii_uppercase(),
            amount_minor: new.amount_minor,
            rate_percent: rate,
            compounding: match rate {
                Some(_) => new.compounding.or(spec.accrual),
                None => new.compounding,
            },
            start: new.start,
            maturity: new.maturity.or_else(|| default_maturity(spec, new.start)),
            notes: new
                .notes
                .map(|n| n.trim().to_string())
                .filter(|n| !n.is_empty()),
        };
        item.validate()?;
        Ok(item)
    }

    pub fn spec(&self) -> &'static KindSpec {
        self.kind.spec()
    }

    /// Refuse what the ledger cannot value: a rate on an item carried at its
    /// amount, a maturity before the start, an amount out of range.
    pub fn validate(&self) -> Result<()> {
        let spec = self.spec();
        if self.name.is_empty() {
            bail!("Give the item a name, e.g. \"HDFC FD\"");
        }
        if self.name.chars().count() > 80 {
            bail!("The name is longer than 80 characters");
        }
        if self.name.chars().any(char::is_control) {
            bail!("The name has control characters");
        }
        if self.notes.as_ref().is_some_and(|n| n.chars().count() > 200) {
            bail!("The notes are longer than 200 characters");
        }
        if self
            .notes
            .as_ref()
            .is_some_and(|n| n.chars().any(char::is_control))
        {
            bail!("The notes have control characters");
        }
        if self.amount_minor <= 0 || self.amount_minor > MAX_MINOR {
            bail!("The amount must be above zero and at most 10^15");
        }
        if self.currency.len() != 3 || !self.currency.chars().all(|c| c.is_ascii_uppercase()) {
            bail!(
                "`{}` is not a 3-letter currency code (e.g. INR, USD)",
                self.currency
            );
        }
        if spec.accrual.is_none() && (self.rate_percent.is_some() || self.compounding.is_some()) {
            if spec.is_liability() {
                bail!(
                    "A {} is carried at the balance you enter, without interest: update it with \
                     `stockwise networth edit {} --amount ...` when it changes",
                    spec.label.to_lowercase(),
                    if self.id == 0 {
                        "ID".to_string()
                    } else {
                        self.id.to_string()
                    }
                );
            }
            bail!(
                "{} is carried at the amount you enter and takes no --rate or --compounding",
                spec.label
            );
        }
        if let Some(r) = self.rate_percent
            && !(0..=MAX_RATE_PERCENT * 10_000).contains(&r.0)
        {
            bail!("The rate must be a percentage from 0 to {MAX_RATE_PERCENT}");
        }
        if let Some(m) = self.maturity
            && m <= self.start
        {
            bail!(
                "The maturity ({m}) must be after the start date ({})",
                self.start
            );
        }
        Ok(())
    }

    /// Liquid on `as_of`: a liquid kind, or matured (the money is payable).
    pub fn liquid_on(&self, as_of: NaiveDate) -> bool {
        !self.spec().is_liability()
            && (self.spec().liquid || self.maturity.is_some_and(|m| m <= as_of))
    }
}

/// `networth.json`: the items and the next id to hand out (ids are never
/// reused, so `networth remove 3` can't hit a newer item).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Ledger {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub next_id: u32,
    #[serde(default)]
    pub items: Vec<Item>,
}

impl Ledger {
    /// The ledger in the data directory (empty if there is none yet).
    pub fn load() -> Result<Self> {
        Self::load_from(&crate::store::data_dir_location()?.join(FILE))
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        let ledger: Self = crate::store::load_from(path)?;
        ledger.check_version(path)?;
        Ok(ledger)
    }

    /// Change the ledger under its lock and save it atomically (owner-only).
    pub fn update<R>(change: impl FnOnce(&mut Self) -> Result<R>) -> Result<R> {
        Self::update_at(&crate::store::path(FILE)?, change)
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

    /// Add `item` under the next id; returns the id.
    pub fn add(&mut self, mut item: Item) -> Result<u32> {
        item.validate()?;
        let id = self
            .next_id
            .max(self.items.iter().map(|i| i.id + 1).max().unwrap_or(1))
            .max(1);
        item.id = id;
        self.items.push(item);
        self.next_id = id + 1;
        Ok(id)
    }

    pub fn get(&self, id: u32) -> Option<&Item> {
        self.items.iter().find(|i| i.id == id)
    }

    pub fn get_mut(&mut self, id: u32) -> Option<&mut Item> {
        self.items.iter_mut().find(|i| i.id == id)
    }

    /// Remove item `id`, keeping the id used.
    pub fn remove(&mut self, id: u32) -> Option<Item> {
        let at = self.items.iter().position(|i| i.id == id)?;
        self.next_id = self.next_id.max(id + 1);
        Some(self.items.remove(at))
    }
}

/// "No item #N" with the ids that exist.
pub fn no_such_item(ledger: &Ledger, id: u32) -> anyhow::Error {
    if ledger.items.is_empty() {
        anyhow::anyhow!("No item #{id}: the net-worth ledger is empty")
    } else {
        let ids: Vec<String> = ledger.items.iter().map(|i| i.id.to_string()).collect();
        anyhow::anyhow!(
            "No item #{id}; `stockwise networth list` shows the items ({})",
            ids.join(", ")
        )
    }
}

// ── Accrual ──

/// `n / d` rounded half away from zero (`d > 0`).
fn div_round(n: i128, d: i128) -> i128 {
    if n >= 0 {
        (n + d / 2) / d
    } else {
        -((-n + d / 2) / d)
    }
}

/// Interest on `v` at `rate` for `num / den` of a year, in the same fixed
/// point as `v`. `None` on overflow.
fn interest(v: i128, rate: Rate, num: i128, den: i128) -> Option<i128> {
    // rate.0 is ten-thousandths of a percent: the fraction is rate.0 / 10^6.
    let n = v.checked_mul(rate.0 as i128)?.checked_mul(num)?;
    Some(div_round(n, den.checked_mul(1_000_000)?))
}

/// Whole periods from `start` compound at rate ÷ `periods`; the part period
/// after the last one earns simple interest on actual days ÷ 365. Period
/// ends are counted from `start` each time, so 31 Jan → 30 Apr → 31 Jul
/// and 29 Feb → 28 Feb → 29 Feb in a leap year.
fn periodic(p: i128, rate: Rate, periods: u32, start: NaiveDate, end: NaiveDate) -> Option<i128> {
    let step = 12 / periods;
    let mut v = p;
    let mut last = start;
    for k in 1u32.. {
        let next = start.checked_add_months(Months::new(step.checked_mul(k)?))?;
        if next > end {
            break;
        }
        v = v.checked_add(interest(v, rate, 1, periods as i128)?)?;
        last = next;
    }
    let days = (end - last).num_days() as i128;
    v.checked_add(interest(v, rate, days, DAYS_PER_YEAR)?)
}

fn last_day_of_month(d: NaiveDate) -> NaiveDate {
    d.with_day(1)
        .and_then(|first| first.checked_add_months(Months::new(1)))
        .and_then(|next| next.pred_opt())
        .unwrap_or(d)
}

/// PPF/EPF: interest on the balance for each month it is in by
/// `credit_day`, added to the balance each 31 March. Interest of completed
/// months of the current financial year is included, not yet added.
fn financial_year(
    p: i128,
    rate: Rate,
    credit_day: u32,
    start: NaiveDate,
    end: NaiveDate,
) -> Option<i128> {
    let mut month = start.with_day(1)?;
    if start.day() > credit_day.max(1) {
        month = month.checked_add_months(Months::new(1))?;
    }
    let mut balance = p;
    let mut months: i128 = 0;
    while last_day_of_month(month) <= end {
        months += 1;
        if month.month() == 3 {
            balance = balance.checked_add(interest(balance, rate, months, 12)?)?;
            months = 0;
        }
        month = month.checked_add_months(Months::new(1))?;
    }
    balance.checked_add(interest(balance, rate, months, 12)?)
}

/// `p` grown at `rate` by `how` from `start` to `end`.
fn grow(
    p: i128,
    rate: Rate,
    how: Compounding,
    credit_day: u32,
    start: NaiveDate,
    end: NaiveDate,
) -> Option<i128> {
    if end <= start || rate.is_zero() {
        return Some(p);
    }
    match how {
        Compounding::Simple => {
            let days = (end - start).num_days() as i128;
            p.checked_add(interest(p, rate, days, DAYS_PER_YEAR)?)
        }
        Compounding::Fy => financial_year(p, rate, credit_day, start, end),
        Compounding::Payout => Some(p),
        periodic_kind => periodic(p, rate, periodic_kind.periods()?, start, end),
    }
}

/// Where an item stands on the valuation date.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// No rate (or 0%): carried at the amount entered.
    Fixed,
    Accruing,
    /// Interest is paid out; the value stays at the amount.
    PaysOut,
    /// On or after maturity: valued at maturity, no further interest.
    Matured,
    /// The date asked for is before the item's start: shown at its amount
    /// (for an RD, the instalments paid by then: none).
    BeforeStart,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Fixed => "fixed",
            Status::Accruing => "accruing",
            Status::PaysOut => "pays out",
            Status::Matured => "matured",
            Status::BeforeStart => "before start",
        }
    }
}

/// An item's value on a date, in its own currency.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Valued {
    pub value_minor: i64,
    pub status: Status,
}

/// The value of `item` on `as_of`: its amount grown at its rate up to
/// `as_of` or its maturity, whichever comes first, rounded to the minor
/// unit. An RD is the sum of its monthly instalments, each grown from its
/// own date. Liabilities, real assets and items without a rate keep their
/// amount.
pub fn value_on(item: &Item, as_of: NaiveDate) -> Result<Valued> {
    let spec = item.spec();
    let end = item.maturity.map_or(as_of, |m| m.min(as_of));
    let rate = item.rate_percent.filter(|_| spec.accrual.is_some());
    let how = item.compounding.or(spec.accrual);
    let status = if as_of < item.start {
        Status::BeforeStart
    } else if item.maturity.is_some_and(|m| m <= as_of) {
        Status::Matured
    } else {
        match (rate, how) {
            (Some(r), Some(Compounding::Payout)) if !r.is_zero() => Status::PaysOut,
            (Some(r), Some(_)) if !r.is_zero() => Status::Accruing,
            _ => Status::Fixed,
        }
    };
    let grown = |principal: i128, from: NaiveDate| match (rate, how) {
        (Some(r), Some(h)) => grow(principal, r, h, spec.credit_day, from, end),
        _ => Some(principal),
    };
    let principal = item.amount_minor as i128 * SCALE;
    let total = if spec.instalments {
        let mut sum: i128 = 0;
        for k in 0u32.. {
            let Some(due) = item.start.checked_add_months(Months::new(k)) else {
                break;
            };
            if due > end || item.maturity.is_some_and(|m| due >= m) {
                break;
            }
            sum = grown(principal, due)
                .and_then(|v| sum.checked_add(v))
                .with_context(|| format!("#{} {}: too large to accrue", item.id, item.name))?;
        }
        sum
    } else {
        grown(principal, item.start)
            .with_context(|| format!("#{} {}: too large to accrue", item.id, item.name))?
    };
    let value_minor = i64::try_from(div_round(total, SCALE))
        .with_context(|| format!("#{} {}: too large to accrue", item.id, item.name))?;
    Ok(Valued {
        value_minor,
        status,
    })
}

// ── The report ──

/// How a portfolio was valued.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Basis {
    /// Live prices, as `portfolio` shows them.
    Live,
    /// Prices could not be fetched: cost basis instead.
    Cost,
}

/// One portfolio's value in the base currency, from the command layer.
#[derive(Debug, Clone, PartialEq)]
pub struct PortfolioValue {
    /// `default` or the portfolio's name.
    pub name: String,
    pub basis: Basis,
    pub value_minor: i64,
    pub holdings: usize,
    /// Holdings without a price or an exchange rate, left out of the value.
    pub left_out: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClassRow {
    pub class: AssetClass,
    pub label: &'static str,
    pub value: f64,
    /// Share of gross assets.
    pub allocation_percent: f64,
    /// Items (portfolios for `listed`) in the class.
    pub count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct PortfolioRow {
    pub name: String,
    pub value: f64,
    pub basis: Basis,
    pub holdings: usize,
    pub left_out: Vec<String>,
}

/// One ledger item as `networth --json` and `networth list --json` print it.
#[derive(Debug, Clone, Serialize)]
pub struct ItemRow {
    pub id: u32,
    pub name: String,
    pub kind: &'static str,
    pub class: AssetClass,
    pub liability: bool,
    pub liquid: bool,
    pub currency: String,
    /// As entered (an RD's monthly instalment).
    pub amount: f64,
    /// On the valuation date, in `currency`.
    pub value: f64,
    /// In the base currency; null without an exchange rate (and in `list`).
    pub value_base: Option<f64>,
    pub rate_percent: Option<f64>,
    pub compounding: Option<Compounding>,
    pub start: NaiveDate,
    pub maturity: Option<NaiveDate>,
    pub status: Status,
    pub notes: Option<String>,
}

impl crate::output::CsvRow for ItemRow {
    const COLUMNS: &'static [&'static str] = &[
        "id",
        "name",
        "kind",
        "class",
        "liability",
        "liquid",
        "currency",
        "amount",
        "value",
        "value_base",
        "rate_percent",
        "compounding",
        "start",
        "maturity",
        "status",
        "notes",
    ];
}

/// An item left out of the totals: no exchange rate into the base.
#[derive(Debug, Clone, Serialize)]
pub struct Unconverted {
    pub id: u32,
    pub name: String,
    pub currency: String,
    pub value: f64,
    pub liability: bool,
}

/// Exact totals in base minor units, behind the rounded report numbers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Totals {
    pub gross_assets: i128,
    pub liabilities: i128,
    pub liquid_assets: i128,
}

impl Totals {
    pub fn net_worth(&self) -> i128 {
        self.gross_assets - self.liabilities
    }

    pub fn liquid_net_worth(&self) -> i128 {
        self.liquid_assets - self.liabilities
    }
}

/// `networth --json`.
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub as_of: NaiveDate,
    pub base_currency: String,
    pub gross_assets: f64,
    pub liabilities: f64,
    pub net_worth: f64,
    /// Cash, listed holdings, liquid kinds and matured items.
    pub liquid_assets: f64,
    /// Liquid assets less every liability.
    pub liquid_net_worth: f64,
    pub by_class: Vec<ClassRow>,
    pub portfolios: Vec<PortfolioRow>,
    pub items: Vec<ItemRow>,
    pub unconverted: Vec<Unconverted>,
    pub notes: Vec<String>,
    #[serde(skip)]
    pub totals: Totals,
}

/// What "liquid" means, for the report footer and the docs.
pub const LIQUID_NOTE: &str = "Liquid net worth: cash, listed holdings, the kinds marked liquid in \
`networth kinds` and matured items, less every liability.";

fn major(minor: i128) -> f64 {
    minor as f64 / 100.0
}

/// `item` valued on `as_of` as a report row; `value_base` stays empty.
pub fn item_row(item: &Item, as_of: NaiveDate) -> Result<(ItemRow, Valued)> {
    let spec = item.spec();
    let v = value_on(item, as_of)?;
    Ok((
        ItemRow {
            id: item.id,
            name: item.name.clone(),
            kind: spec.key,
            class: spec.class,
            liability: spec.is_liability(),
            liquid: item.liquid_on(as_of),
            currency: item.currency.clone(),
            amount: major(item.amount_minor as i128),
            value: major(v.value_minor as i128),
            value_base: None,
            rate_percent: item.rate_percent.map(Rate::percent),
            compounding: item.compounding,
            start: item.start,
            maturity: item.maturity,
            status: v.status,
            notes: item.notes.clone(),
        },
        v,
    ))
}

/// Net worth on `as_of` in `base`: the ledger items (accrued, converted at
/// `rate`: units of base per unit of a currency) plus the portfolios'
/// values, which are today's. An item without a rate is listed under
/// `unconverted` and left out of every total, never added at a wrong value.
pub fn report(
    items: &[Item],
    portfolios: Vec<PortfolioValue>,
    as_of: NaiveDate,
    today: NaiveDate,
    base: &str,
    rate: impl Fn(&str) -> Option<f64>,
) -> Report {
    let base = base.to_ascii_uppercase();
    let mut totals = Totals::default();
    let mut by_class: Vec<(AssetClass, i128, usize)> =
        AssetClass::ASSETS.iter().map(|c| (*c, 0, 0)).collect();
    let mut add_class = |class: AssetClass, v: i128| {
        if let Some(row) = by_class.iter_mut().find(|r| r.0 == class) {
            row.1 += v;
            row.2 += 1;
        }
    };
    let mut notes = Vec::new();

    let mut portfolio_rows = Vec::new();
    for p in portfolios {
        let v = p.value_minor as i128;
        totals.gross_assets += v;
        totals.liquid_assets += v;
        add_class(AssetClass::Listed, v);
        if p.basis == Basis::Cost {
            notes.push(format!(
                "Portfolio '{}': prices could not be fetched, so it is valued at cost basis.",
                p.name
            ));
        }
        if !p.left_out.is_empty() {
            notes.push(format!(
                "Portfolio '{}': {} left out (no price or exchange rate): {}.",
                p.name,
                plural(p.left_out.len(), "holding"),
                p.left_out.join(", ")
            ));
        }
        portfolio_rows.push(PortfolioRow {
            name: p.name,
            value: major(v),
            basis: p.basis,
            holdings: p.holdings,
            left_out: p.left_out,
        });
    }

    let mut rows = Vec::new();
    let mut unconverted = Vec::new();
    let mut matured = Vec::new();
    let mut pays_out = false;
    for item in items {
        let (mut row, v) = match item_row(item, as_of) {
            Ok(r) => r,
            Err(e) => {
                notes.push(format!("{e:#}; left out."));
                continue;
            }
        };
        let spec = item.spec();
        let r = if item.currency.eq_ignore_ascii_case(&base) {
            Some(1.0)
        } else {
            rate(&item.currency)
        };
        let Some(r) = r else {
            unconverted.push(Unconverted {
                id: item.id,
                name: item.name.clone(),
                currency: item.currency.clone(),
                value: row.value,
                liability: spec.is_liability(),
            });
            rows.push(row);
            continue;
        };
        let in_base = crate::money::times(v.value_minor, r) as i128;
        row.value_base = Some(major(in_base));
        if spec.is_liability() {
            totals.liabilities += in_base;
        } else {
            totals.gross_assets += in_base;
            if row.liquid {
                totals.liquid_assets += in_base;
            }
            add_class(spec.class, in_base);
        }
        match v.status {
            Status::Matured => matured.push(format!("#{} {}", item.id, item.name)),
            Status::PaysOut => pays_out = true,
            _ => {}
        }
        rows.push(row);
    }

    if as_of != today {
        notes.push(format!(
            "Ledger items are valued on {as_of}; portfolios and exchange rates are today's."
        ));
    }
    if !unconverted.is_empty() {
        notes.push(format!(
            "{} without an exchange rate into {base} {} left out of the totals (listed under unconverted).",
            plural(unconverted.len(), "item"),
            if unconverted.len() == 1 { "is" } else { "are" }
        ));
    }
    if !matured.is_empty() {
        notes.push(format!(
            "Matured, valued at maturity without further interest: {}. Edit or remove them once paid out.",
            matured.join(", ")
        ));
    }
    if pays_out {
        notes.push(
            "Items marked 'pays out' (SGB coupons, payout deposits) pay their interest out; their value stays at the amount."
                .into(),
        );
    }

    let gross = totals.gross_assets;
    let by_class = by_class
        .into_iter()
        .filter(|(_, v, n)| *n > 0 || *v != 0)
        .map(|(class, v, n)| ClassRow {
            class,
            label: class.label(),
            value: major(v),
            allocation_percent: if gross > 0 {
                crate::output::round(v as f64 / gross as f64 * 100.0, 2)
            } else {
                0.0
            },
            count: n,
        })
        .collect();

    Report {
        as_of,
        base_currency: base,
        gross_assets: major(totals.gross_assets),
        liabilities: major(totals.liabilities),
        net_worth: major(totals.net_worth()),
        liquid_assets: major(totals.liquid_assets),
        liquid_net_worth: major(totals.liquid_net_worth()),
        by_class,
        portfolios: portfolio_rows,
        items: rows,
        unconverted,
        notes,
        totals,
    }
}

fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else {
        format!("{n} {word}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    fn kind(k: &str) -> Kind {
        Kind::find(k).unwrap()
    }

    fn item(k: &str, amount: &str, rate: Option<&str>, start: &str) -> Item {
        Item::new(
            NewItem {
                kind: kind(k),
                name: format!("test {k}"),
                amount_minor: parse_amount(amount).unwrap(),
                currency: None,
                rate: rate.map(|r| parse_rate(r).unwrap()),
                compounding: None,
                start: d(start),
                maturity: None,
                notes: None,
            },
            "INR",
        )
        .unwrap()
    }

    fn value(item: &Item, on: &str) -> i64 {
        value_on(item, d(on)).unwrap().value_minor
    }

    #[test]
    fn amounts_parse_exactly_in_minor_units() {
        assert_eq!(parse_amount("450000"), Ok(45_000_000));
        assert_eq!(parse_amount("4.5L"), Ok(45_000_000));
        assert_eq!(parse_amount("2cr"), Ok(2_000_000_000));
        assert_eq!(parse_amount("50k"), Ok(5_000_000));
        assert_eq!(parse_amount("1,20,000.50"), Ok(12_000_050));
        assert_eq!(parse_amount("₹2L"), Ok(20_000_000));
        assert_eq!(parse_amount("$1.2m"), Ok(120_000_000));
        // 0.1 + 0.2 trouble does not arise: decimal digits, not floats.
        assert_eq!(parse_amount("0.29"), Ok(29));
        // Below a minor unit rounds half up.
        assert_eq!(parse_amount("1.005"), Ok(101));
        for bad in ["", "abc", "0", "-5", "1.2.3", "5x", "0.001"] {
            assert!(parse_amount(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn rates_parse_exactly() {
        assert_eq!(parse_rate("7.1"), Ok(Rate(71_000)));
        assert_eq!(parse_rate("7.25%"), Ok(Rate(72_500)));
        assert_eq!(parse_rate("0"), Ok(Rate(0)));
        assert_eq!(parse_rate("7.12345"), Ok(Rate(71_235)));
        assert!(parse_rate("51").is_err());
        assert!(parse_rate("-1").is_err());
        assert!(parse_rate("seven").is_err());
        assert_eq!(Rate(71_000).to_string(), "7.1%");
        assert_eq!(Rate(25_000).to_string(), "2.5%");
        assert_eq!(Rate(80_000).to_string(), "8%");
        assert_eq!(parse_rate_setting("none"), Ok(Setting(None)));
        assert_eq!(
            parse_date_setting("2030-01-01"),
            Ok(Setting(Some(d("2030-01-01"))))
        );
    }

    #[test]
    fn kinds_are_unique_and_found_by_alias() {
        let mut seen = std::collections::HashSet::new();
        for k in KINDS {
            assert!(seen.insert(k.key), "duplicate kind {}", k.key);
            for a in k.aliases {
                assert!(seen.insert(a), "alias {a} of {} is taken", k.key);
            }
            // A rate fixed by the scheme needs an accrual to apply to.
            assert!(k.rate.is_none() || k.accrual.is_some(), "{}", k.key);
            // Liabilities and real assets never accrue.
            if matches!(k.class, C::Liability | C::RealEstate | C::Other) {
                assert!(k.accrual.is_none(), "{}", k.key);
                assert!(!k.liquid, "{}", k.key);
            }
        }
        assert_eq!(kind("Roth 401(k)").key(), "roth-401k");
        assert_eq!(kind("NPS").key(), "nps-tier1");
        assert_eq!(kind("home_loan").key(), "mortgage");
        assert_eq!(kind("gold").key(), "gold-physical");
        assert!(parse_kind("crypto-wallet").is_err());
        for k in [
            "cash",
            "bank",
            "hysa",
            "money-market",
            "fd",
            "rd",
            "cd",
            "t-bill",
            "i-bond",
            "gilt",
            "nsi",
            "gic",
            "sgb",
            "epf",
            "vpf",
            "ppf",
            "nps-tier1",
            "nps-tier2",
            "401k",
            "roth-401k",
            "ira",
            "roth-ira",
            "hsa",
            "isa",
            "lisa",
            "sipp",
            "workplace-pension",
            "rrsp",
            "tfsa",
            "fhsa",
            "super",
            "cpf",
            "srs",
            "nisa",
            "ideco",
            "gold-physical",
            "real-estate",
            "other",
            "mortgage",
            "personal-loan",
            "education-loan",
            "margin",
            "credit-card",
        ] {
            assert_eq!(kind(k).key(), k);
        }
    }

    #[test]
    fn fd_compounds_quarterly_with_simple_interest_for_a_part_quarter() {
        // ₹2,00,000 at 7.25%, compounded quarterly: P × (1 + 0.0725/4)^4.
        let fd = item("fd", "2L", Some("7.25"), "2025-01-01");
        assert_eq!(fd.compounding, Some(Compounding::Quarterly));
        assert_eq!(value(&fd, "2026-01-01"), 21_489_900);
        // One quarter (to 1 April), then 45 days at 7.25% × 45/365.
        assert_eq!(value(&fd, "2025-05-16"), 20_544_507);
        // Two years, eight quarters, from 31 March (quarter ends clamp to
        // 30 June, 30 September, 31 December).
        let fd = item("fd", "200000", Some("7.25"), "2025-03-31");
        assert_eq!(value(&fd, "2027-03-31"), 23_090_791);
        // Before any interest: the amount.
        assert_eq!(value(&fd, "2025-03-31"), 20_000_000);
    }

    #[test]
    fn fd_stops_at_maturity_and_is_flagged() {
        let mut fd = item("fd", "2L", Some("7.25"), "2025-01-01");
        fd.maturity = Some(d("2026-01-01"));
        let at = value_on(&fd, d("2026-06-30")).unwrap();
        assert_eq!(at.value_minor, 21_489_900);
        assert_eq!(at.status, Status::Matured);
        assert_eq!(
            value_on(&fd, d("2025-12-31")).unwrap().status,
            Status::Accruing
        );
        // Matured money is payable: liquid.
        assert!(!fd.liquid_on(d("2025-12-31")));
        assert!(fd.liquid_on(d("2026-01-01")));
    }

    #[test]
    fn ppf_compounds_annually_on_31_march_with_the_fifth_of_month_rule() {
        // In by the 5th: April earns interest. 12 months at 7.1% credited
        // on 31 March 2025, then a second year on the new balance.
        let ppf = item("ppf", "100000", Some("7.1"), "2024-04-01");
        assert_eq!(ppf.compounding, Some(Compounding::Fy));
        assert_eq!(value(&ppf, "2025-03-31"), 10_710_000);
        assert_eq!(value(&ppf, "2026-03-31"), 11_470_410);
        // Mid-year: six completed months of interest on the credited balance.
        assert_eq!(value(&ppf, "2025-10-15"), 11_090_205);
        // After the 5th: April earns nothing, 11 months do.
        let late = item("ppf", "100000", Some("7.1"), "2024-04-10");
        assert_eq!(value(&late, "2025-03-31"), 10_650_833);
        // A month not yet completed earns nothing.
        assert_eq!(value(&ppf, "2024-04-29"), 10_000_000);
    }

    #[test]
    fn ppf_matures_after_15_financial_years() {
        // Opened in FY 2021-22: matures 1 April 2037.
        let ppf = item("ppf", "4.5L", Some("7.1"), "2021-04-05");
        assert_eq!(ppf.maturity, Some(d("2037-04-01")));
        // Opened in March (FY 2020-21): 1 April 2036.
        let march = item("ppf", "4.5L", Some("7.1"), "2021-03-15");
        assert_eq!(march.maturity, Some(d("2036-04-01")));
        // 15 credits of 7.1% to 31 March 2036: 4,50,000 × 1.071^15.
        let mut fifteen = ppf.clone();
        fifteen.maturity = Some(d("2036-04-01"));
        let at = value_on(&fifteen, d("2040-01-01")).unwrap();
        assert_eq!(at.value_minor, 125_908_363);
        assert_eq!(at.status, Status::Matured);
    }

    #[test]
    fn epf_credits_each_31_march() {
        let epf = item("epf", "5L", Some("8.25"), "2025-03-31");
        assert_eq!(value(&epf, "2026-03-31"), 54_125_000);
    }

    #[test]
    fn simple_interest_counts_actual_days_over_365_in_a_leap_year() {
        let t = item("t-bill", "100000", Some("10"), "2024-01-01");
        assert_eq!(t.compounding, Some(Compounding::Simple));
        // 2024 has 366 days: 10% × 366/365.
        assert_eq!(value(&t, "2025-01-01"), 11_002_740);
        // To 29 February: 59 days, 10% × 59/365 = ₹1,616.44.
        assert_eq!(value(&t, "2024-02-29"), 10_161_644);
    }

    #[test]
    fn annual_periods_from_29_february_clamp_and_return() {
        let mut gic = item("gic", "100000", Some("10"), "2024-02-29");
        gic.compounding = Some(Compounding::Annual);
        // 28 Feb 2025 completes the first year.
        assert_eq!(value(&gic, "2025-02-28"), 11_000_000);
        // Then one day at 10% × 1/365 on ₹1,10,000.
        assert_eq!(value(&gic, "2025-03-01"), 11_003_014);
        // Four whole years to the next 29 February: 1.1^4.
        assert_eq!(value(&gic, "2028-02-29"), 14_641_000);
    }

    #[test]
    fn monthly_compounding() {
        let mut cd = item("cd", "100000", Some("6"), "2025-01-15");
        cd.currency = "USD".into();
        assert_eq!(value(&cd, "2026-01-15"), 10_616_778);
    }

    #[test]
    fn rd_sums_monthly_instalments_each_compounded_quarterly() {
        let mut rd = item("rd", "5000", Some("7"), "2025-01-10");
        rd.maturity = Some(d("2026-01-10"));
        // Twelve instalments of ₹5,000; the one due on maturity is not paid.
        let at = value_on(&rd, d("2026-01-10")).unwrap();
        assert_eq!(at.value_minor, 6_231_500);
        assert_eq!(at.status, Status::Matured);
        // Three instalments paid by 10 March, before any quarter completes.
        let mut no_rate = rd.clone();
        no_rate.rate_percent = None;
        assert_eq!(value(&no_rate, "2025-03-10"), 1_500_000);
        assert_eq!(value(&rd, "2025-01-09"), 0);
    }

    #[test]
    fn sgb_pays_its_coupon_out_and_matures_in_eight_years() {
        let sgb = item("sgb", "60000", None, "2023-03-14");
        assert_eq!(sgb.rate_percent, Some(Rate(25_000)));
        assert_eq!(sgb.compounding, Some(Compounding::Payout));
        assert_eq!(sgb.maturity, Some(d("2031-03-14")));
        let at = value_on(&sgb, d("2026-11-30")).unwrap();
        assert_eq!((at.value_minor, at.status), (6_000_000, Status::PaysOut));
        assert_eq!(sgb.spec().class, AssetClass::Gold);
    }

    #[test]
    fn items_without_a_rate_and_liabilities_keep_their_amount() {
        let house = item("real-estate", "1.2cr", None, "2020-01-01");
        let loan = item("mortgage", "45L", None, "2020-01-01");
        for i in [&house, &loan] {
            let at = value_on(i, d("2030-01-01")).unwrap();
            assert_eq!(at.value_minor, i.amount_minor);
            assert_eq!(at.status, Status::Fixed);
        }
        // A rate on a loan is refused: the balance is what the user enters.
        let err = Item::new(
            NewItem {
                kind: kind("mortgage"),
                name: "Home loan".into(),
                amount_minor: 100,
                currency: None,
                rate: Some(Rate(85_000)),
                compounding: None,
                start: d("2024-01-01"),
                maturity: None,
                notes: None,
            },
            "INR",
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("balance you enter"), "{err:#}");
        // A maturity before the start is refused.
        let mut bad = item("fd", "1000", Some("7"), "2025-01-01");
        bad.maturity = Some(d("2024-12-31"));
        assert!(bad.validate().is_err());
    }

    #[test]
    fn currency_defaults_to_the_accounts_country_then_the_market() {
        assert_eq!(item("401k", "85000", None, "2025-01-01").currency, "USD");
        assert_eq!(item("isa", "20000", None, "2025-01-01").currency, "GBP");
        assert_eq!(item("ppf", "1L", None, "2025-01-01").currency, "INR");
        assert_eq!(item("fd", "1L", None, "2025-01-01").currency, "INR");
        let us = Item::new(
            NewItem {
                kind: kind("cash"),
                name: "Checking".into(),
                amount_minor: 100,
                currency: None,
                rate: None,
                compounding: None,
                start: d("2025-01-01"),
                maturity: None,
                notes: None,
            },
            "USD",
        )
        .unwrap();
        assert_eq!(us.currency, "USD");
        // Without a rate nothing compounds, and no compounding is stored.
        assert_eq!(us.compounding, None);
    }

    #[test]
    fn ledger_ids_are_never_reused_and_the_file_round_trips() {
        let dir = std::env::temp_dir().join(format!("stockwise-networth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join(FILE);
        let a = Ledger::update_at(&path, |l| {
            l.add(item("fd", "2L", Some("7.25"), "2025-01-01"))
        })
        .unwrap();
        let b = Ledger::update_at(&path, |l| {
            l.add(item("ppf", "1L", Some("7.1"), "2025-04-01"))
        })
        .unwrap();
        assert_eq!((a, b), (1, 2));
        Ledger::update_at(&path, |l| Ok(l.remove(2))).unwrap();
        let c =
            Ledger::update_at(&path, |l| l.add(item("cash", "50k", None, "2025-01-01"))).unwrap();
        assert_eq!(c, 3);
        let ledger = Ledger::load_from(&path).unwrap();
        assert_eq!(ledger.version, SCHEMA_VERSION);
        let ids: Vec<u32> = ledger.items.iter().map(|i| i.id).collect();
        assert_eq!(ids, [1, 3]);
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw["items"][0]["kind"], "fd");
        assert_eq!(raw["items"][0]["amount_minor"], 20_000_000);
        assert_eq!(raw["items"][0]["rate_percent"], 7.25);
        assert_eq!(raw["items"][0]["compounding"], "quarterly");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // An unknown kind is an error, not silently some other kind.
        std::fs::write(
            &path,
            r#"{"items":[{"id":1,"name":"x","kind":"spaceship","currency":"INR","amount_minor":1,"start":"2025-01-01"}]}"#,
        )
        .unwrap();
        let err = Ledger::load_from(&path).unwrap_err();
        assert!(
            format!("{err:#}").contains("unknown kind `spaceship`"),
            "{err:#}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn fake_portfolio(value_minor: i64) -> PortfolioValue {
        PortfolioValue {
            name: "default".into(),
            basis: Basis::Live,
            value_minor,
            holdings: 3,
            left_out: Vec::new(),
        }
    }

    #[test]
    fn net_worth_is_assets_less_liabilities_plus_the_portfolio() {
        let today = d("2026-11-30");
        let mut fd = item("fd", "2L", None, "2026-01-01");
        fd.id = 1;
        let mut cash = item("bank", "50000", None, "2026-01-01");
        cash.id = 2;
        let mut epf = item("epf", "5L", None, "2026-01-01");
        epf.id = 3;
        let mut loan = item("personal-loan", "1.5L", None, "2026-01-01");
        loan.id = 4;
        let r = report(
            &[fd, cash, epf, loan],
            vec![fake_portfolio(30_000_000)],
            today,
            today,
            "INR",
            |_| None,
        );
        // 2,00,000 + 50,000 + 5,00,000 + 3,00,000 (portfolio) = 10,50,000.
        assert_eq!(r.totals.gross_assets, 105_000_000);
        assert_eq!(r.totals.liabilities, 15_000_000);
        assert_eq!(r.totals.net_worth(), 90_000_000);
        // Liquid: the bank account and the portfolio, less the loan.
        assert_eq!(r.totals.liquid_assets, 35_000_000);
        assert_eq!(r.totals.liquid_net_worth(), 20_000_000);
        assert_eq!(r.net_worth, 900_000.0);
        assert_eq!(r.liquid_net_worth, 200_000.0);
        let class = |c: AssetClass| r.by_class.iter().find(|row| row.class == c).unwrap();
        assert_eq!(class(AssetClass::Listed).value, 300_000.0);
        assert_eq!(class(AssetClass::Listed).allocation_percent, 28.57);
        assert_eq!(class(AssetClass::Retirement).allocation_percent, 47.62);
        assert_eq!(class(AssetClass::FixedIncome).allocation_percent, 19.05);
        assert_eq!(class(AssetClass::Cash).allocation_percent, 4.76);
        // Classes with nothing in them are not listed.
        assert!(
            r.by_class
                .iter()
                .all(|row| row.class != AssetClass::RealEstate)
        );
        assert!(r.notes.is_empty(), "{:?}", r.notes);
    }

    #[test]
    fn foreign_items_convert_or_are_listed_unconverted() {
        let today = d("2026-11-30");
        let mut k401 = item("401k", "10000", None, "2026-01-01");
        k401.id = 1;
        let mut isa = item("isa", "1000", None, "2026-01-01");
        isa.id = 2;
        let r = report(
            &[k401, isa],
            vec![fake_portfolio(0)],
            today,
            today,
            "INR",
            |c| (c == "USD").then_some(83.25),
        );
        // $10,000 at ₹83.25; the ISA has no GBP rate: out of the totals.
        assert_eq!(r.totals.gross_assets, 83_250_000);
        assert_eq!(r.unconverted.len(), 1);
        assert_eq!(r.unconverted[0].currency, "GBP");
        assert_eq!(r.items[0].value_base, Some(832_500.0));
        assert_eq!(r.items[1].value_base, None);
        assert!(
            r.notes
                .iter()
                .any(|n| n.contains("1 item without an exchange rate into INR"))
        );
    }

    #[test]
    fn as_of_accrues_items_and_notes_that_the_portfolio_is_todays() {
        let today = d("2025-01-01");
        let mut fd = item("fd", "2L", Some("7.25"), "2025-01-01");
        fd.id = 1;
        let mut offline = fake_portfolio(10_000);
        offline.basis = Basis::Cost;
        offline.left_out = vec!["AAPL".into()];
        let r = report(&[fd], vec![offline], d("2026-01-01"), today, "inr", |_| {
            None
        });
        assert_eq!(r.base_currency, "INR");
        assert_eq!(r.totals.gross_assets, 21_489_900 + 10_000);
        assert!(r.notes.iter().any(|n| n.contains("valued at cost basis")));
        assert!(r.notes.iter().any(|n| n.contains("1 holding left out")));
        assert!(
            r.notes
                .iter()
                .any(|n| n.contains("portfolios and exchange rates are today's"))
        );
    }

    #[test]
    fn report_json_shape() {
        let today = d("2026-11-30");
        let mut fd = item("fd", "2L", Some("7.25"), "2026-01-01");
        fd.id = 1;
        fd.maturity = Some(d("2027-03-31"));
        let mut loan = item("mortgage", "45L", None, "2026-01-01");
        loan.id = 2;
        let r = report(
            &[fd, loan],
            vec![fake_portfolio(12_345_678)],
            today,
            today,
            "INR",
            |_| None,
        );
        let v = serde_json::to_value(&r).unwrap();
        let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "as_of",
                "base_currency",
                "gross_assets",
                "liabilities",
                "net_worth",
                "liquid_assets",
                "liquid_net_worth",
                "by_class",
                "portfolios",
                "items",
                "unconverted",
                "notes",
            ]
        );
        assert_eq!(v["as_of"], "2026-11-30");
        assert_eq!(v["liabilities"], 4_500_000.0);
        assert_eq!(v["portfolios"][0]["value"], 123_456.78);
        assert_eq!(v["portfolios"][0]["basis"], "live");
        let class_keys: Vec<&str> = v["by_class"][0]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            class_keys,
            ["class", "label", "value", "allocation_percent", "count"]
        );
        assert_eq!(v["by_class"][0]["class"], "listed");
        assert_eq!(v["by_class"][1]["class"], "fixed_income");
        let item = &v["items"][0];
        let item_keys: Vec<&str> = item
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(item_keys, <ItemRow as crate::output::CsvRow>::COLUMNS);
        assert_eq!(item["kind"], "fd");
        assert_eq!(item["class"], "fixed_income");
        assert_eq!(item["rate_percent"], 7.25);
        assert_eq!(item["compounding"], "quarterly");
        assert_eq!(item["maturity"], "2027-03-31");
        assert_eq!(item["status"], "accruing");
        assert_eq!(v["items"][1]["liability"], true);
        assert_eq!(v["items"][1]["status"], "fixed");
        assert!(v["unconverted"].as_array().unwrap().is_empty());
    }
}
