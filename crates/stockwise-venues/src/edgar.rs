//! Company figures of US shares from the SEC's EDGAR, each with the day on which it was filed.
//!
//! <https://www.sec.gov/search-filings/edgar-application-programming-interfaces>. The data is free to reuse. The SEC
//! wants to know who asks, at most 10 times a second, so a request carries the contact that the user wrote in the settings.
//!
//! Every filing gives one [`Report`]: what was known once it was there. A figure that was corrected later counts
//! with its old value until the day of the correction.

use crate::http::{USER_AGENT, http_client_builder, map_reqwest_error};
use crate::traits::VenueError;
use chrono::{Days, NaiveDate};
use flate2::read::GzDecoder;
use reqwest::{Client, StatusCode, header};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::str::FromStr;
use std::time::Duration;
use tokio::time::Instant;

const VENUE: &str = "SEC EDGAR";
/// Half of what the SEC allows.
const BETWEEN: Duration = Duration::from_millis(200);
/// The large answers have some megabytes.
const TIMEOUT_SECS: u64 = 60;
/// No answer is that large. It keeps a packed one from filling the memory.
const MOST_BYTES: u64 = 200_000_000;

/// What a company earned, by the names it is reported under. The first one that covers two years counts.
const REVENUE: [&str; 5] = [
    "RevenueFromContractWithCustomerExcludingAssessedTax",
    "Revenues",
    "RevenueFromContractWithCustomerIncludingAssessedTax",
    "SalesRevenueNet",
    "RevenuesNetOfInterestExpense",
];
const INCOME: [&str; 1] = ["NetIncomeLoss"];
const OPERATING_INCOME: [&str; 1] = ["OperatingIncomeLoss"];
const ASSETS: [&str; 1] = ["Assets"];
const CURRENT_LIABILITIES: [&str; 1] = ["LiabilitiesCurrent"];
const EQUITY: [&str; 1] = ["StockholdersEquity"];
/// Long-term debt with the part that is due within a year.
const DEBT: [&str; 2] = [
    "LongTermDebt",
    "LongTermDebtAndCapitalLeaseObligationsIncludingCurrentMaturities",
];
const DEBT_LATER: &str = "LongTermDebtNoncurrent";
const DEBT_SOON: &str = "LongTermDebtCurrent";
/// Borrowed for less than a year. Added where it is reported: the total, which has the commercial paper in it already, or that
/// paper alone.
const SHORT_DEBT: [&str; 2] = ["ShortTermBorrowings", "CommercialPaper"];

/// A company in the SEC's list of symbols.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Company {
    /// Its number at the SEC.
    pub cik: u64,
    /// As in the list, such as `BRK-B`.
    pub symbol: String,
}

/// A Form `8-K` (or `8-K/A`) filing returned from the SEC submissions endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Filing8k {
    /// SEC accession number (with hyphens, e.g. `"0000320193-26-000001"`).
    pub accession_number: String,
    /// Date filed with the SEC.
    pub filing_date: NaiveDate,
    /// Item numbers listed on the filing (e.g. `["3.03", "5.03", "8.01"]`).
    pub items: Vec<String>,
    /// Primary document filename (e.g. `"aapl-20260115.htm"`).
    pub primary_document: String,
    /// Official EDGAR archive URL for this filing.
    pub url: String,
}

/// What kind of filer stands behind a symbol, and what it filed last.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Filer {
    /// Whether it is a fund, which has no revenue and no earnings of its own.
    pub fund: bool,
    /// The industry as the SEC names it today.
    pub industry: Option<String>,
    /// The number of its newest quarterly or yearly report.
    pub newest: Option<String>,
}

/// What was known of a company once a filing was there.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    /// The day of the filing.
    pub filed: NaiveDate,
    /// The numbers of the filings of that day. A correction can come on the same day.
    pub filings: BTreeSet<String>,
    /// The end of the newest period in it.
    pub period_end: NaiveDate,
    /// The last four quarters against the four before. `None` when one of them is missing or the earlier ones were
    /// not above zero.
    pub revenue_growth: Option<Decimal>,
    pub earnings_growth: Option<Decimal>,
    /// Net income of the last four quarters.
    pub net_income: Option<Decimal>,
    pub equity: Option<Decimal>,
    pub debt: Option<Decimal>,
    /// Operating income of the last four quarters over capital employed (assets minus current liabilities).
    #[serde(default)]
    pub roce: Option<Decimal>,
    /// How many shares there were, and on which day. `None` for a company with several classes.
    pub shares: Option<(NaiveDate, Decimal)>,
}

/// What is wrong with a contact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ContactError {
    #[error("must be plain text of at most 200 letters, such as a name and a mail address")]
    NotPlain,
    #[error("needs a mail address or a web address, by which the SEC can reach you")]
    NoAddress,
}

/// A contact that can be sent.
pub fn check_contact(contact: &str) -> Result<&str, ContactError> {
    let contact = contact.trim();
    let plain = contact.chars().all(|c| c.is_ascii_graphic() || c == ' ');
    if contact.is_empty() || contact.len() > 200 || !plain {
        return Err(ContactError::NotPlain);
    }
    if !contact.contains('@') && !contact.contains("://") {
        return Err(ContactError::NoAddress);
    }
    Ok(contact)
}

/// Asks the SEC, slowly.
pub struct Edgar {
    client: Client,
    agent: String,
    www: String,
    data: String,
    next: tokio::sync::Mutex<Option<Instant>>,
}

impl Edgar {
    /// `contact` is what the user wrote in the settings.
    pub fn new(contact: &str) -> Result<Self, VenueError> {
        Self::with_base_urls(contact, "https://www.sec.gov", "https://data.sec.gov")
    }

    /// The same from other addresses, for tests.
    pub fn with_base_urls(contact: &str, www: &str, data: &str) -> Result<Self, VenueError> {
        let contact =
            check_contact(contact).map_err(|why| VenueError::Http(format!("the contact {why}")))?;
        let client = http_client_builder(TIMEOUT_SECS).build();
        Ok(Self {
            client: client
                .map_err(|e| VenueError::Http(format!("failed to build HTTP client: {e}")))?,
            agent: format!("{USER_AGENT} {contact}"),
            www: www.trim_end_matches('/').into(),
            data: data.trim_end_matches('/').into(),
            next: tokio::sync::Mutex::new(None),
        })
    }

    async fn get(&self, url: String) -> Result<Value, VenueError> {
        {
            let mut next = self.next.lock().await;
            if let Some(at) = *next {
                tokio::time::sleep_until(at).await;
            }
            *next = Some(Instant::now() + BETWEEN);
        }
        // The answers are many times smaller when they are packed.
        let request = (self.client.get(url))
            .header(header::USER_AGENT, &self.agent)
            .header(header::ACCEPT_ENCODING, "gzip");
        let response = request
            .send()
            .await
            .map_err(|e| map_reqwest_error(VENUE, e))?;
        let status = response.status();
        let packed = response
            .headers()
            .get(header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("gzip"));
        match status {
            StatusCode::OK => {}
            StatusCode::NOT_FOUND => {
                return Err(VenueError::NotFound(format!("{VENUE}: HTTP 404")));
            }
            StatusCode::TOO_MANY_REQUESTS => {
                return Err(VenueError::RateLimited {
                    venue: VENUE.into(),
                    retry_after_ms: None,
                });
            }
            StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED => {
                return Err(VenueError::Rejected {
                    venue: VENUE.into(),
                    reason: format!("HTTP {}", status.as_u16()),
                });
            }
            _ => {
                return Err(VenueError::Http(format!(
                    "{VENUE}: HTTP {}",
                    status.as_u16()
                )));
            }
        }
        if response
            .content_length()
            .is_some_and(|len| len > MOST_BYTES)
        {
            return Err(VenueError::Http(format!(
                "{VENUE}: the answer is too large"
            )));
        }
        let mut body = Vec::new();
        let mut response = response;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| map_reqwest_error(VENUE, e))?
        {
            if body.len().saturating_add(chunk.len()) as u64 > MOST_BYTES {
                return Err(VenueError::Http(format!(
                    "{VENUE}: the answer is too large"
                )));
            }
            body.extend_from_slice(&chunk);
        }
        parse_body(&body, packed, MOST_BYTES)
    }

    /// Every symbol that the SEC knows today. Former ones are not in it.
    pub async fn companies(&self) -> Result<Vec<Company>, VenueError> {
        let found = companies(
            &self
                .get(format!("{}/files/company_tickers_exchange.json", self.www))
                .await?,
        );
        if found.is_empty() {
            return Err(VenueError::Http(format!(
                "{VENUE}: the list of symbols cannot be read"
            )));
        }
        Ok(found)
    }

    /// Who stands behind `cik`.
    pub async fn filer(&self, cik: u64) -> Result<Filer, VenueError> {
        Ok(filer(
            &self
                .get(format!("{}/submissions/CIK{cik:010}.json", self.data))
                .await?,
        ))
    }

    /// Recent Form `8-K` (and `8-K/A`) filings for `cik`, with official archive URLs.
    pub async fn filings_8k(&self, cik: u64) -> Result<Vec<Filing8k>, VenueError> {
        match self
            .get(format!("{}/submissions/CIK{cik:010}.json", self.data))
            .await
        {
            Ok(answer) => Ok(filings_8k(cik, &answer)),
            Err(VenueError::NotFound(_)) => Ok(Vec::new()),
            Err(err) => Err(err),
        }
    }

    /// Everything that `cik` reported, by filing. Empty for one that never reported figures.
    pub async fn reports(&self, cik: u64) -> Result<Vec<Report>, VenueError> {
        match self
            .get(format!(
                "{}/api/xbrl/companyfacts/CIK{cik:010}.json",
                self.data
            ))
            .await
        {
            Ok(facts) => Ok(reports(&facts)),
            Err(VenueError::NotFound(_)) => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }
}

fn parse_body(body: &[u8], packed: bool, limit: u64) -> Result<Value, VenueError> {
    let read = if packed {
        let mut unpacked = Vec::new();
        GzDecoder::new(body)
            .take(limit.saturating_add(1))
            .read_to_end(&mut unpacked)
            .map_err(|_| VenueError::Http(format!("{VENUE}: the answer cannot be read")))?;
        if unpacked.len() as u64 > limit {
            return Err(VenueError::Http(format!(
                "{VENUE}: the answer is too large"
            )));
        }
        serde_json::from_slice(&unpacked)
    } else {
        if body.len() as u64 > limit {
            return Err(VenueError::Http(format!(
                "{VENUE}: the answer is too large"
            )));
        }
        serde_json::from_slice(body)
    };
    read.map_err(|_| VenueError::Http(format!("{VENUE}: the answer cannot be read")))
}

fn companies(answer: &Value) -> Vec<Company> {
    let column = |name: &str| {
        let fields = answer["fields"].as_array()?;
        fields.iter().position(|field| field == name)
    };
    let (Some(cik), Some(symbol)) = (column("cik"), column("ticker")) else {
        return Vec::new();
    };
    let rows = answer["data"].as_array().into_iter().flatten();
    rows.filter_map(|row| {
        Some(Company {
            cik: row[cik].as_u64()?,
            symbol: row[symbol].as_str()?.to_ascii_uppercase(),
        })
    })
    .collect()
}

fn filer(answer: &Value) -> Filer {
    // Trusts that hold gold or futures report like a company.
    const COMMODITY_TRUST: &str = "6221";
    let sic = answer["sic"].as_str().unwrap_or_default();
    let recent = &answer["filings"]["recent"];
    let mut forms = recent["form"].as_array().into_iter().flatten();
    let newest = forms.position(|form| form.as_str().is_some_and(is_report));
    let newest = newest.and_then(|n| recent["accessionNumber"][n].as_str());
    Filer {
        fund: answer["entityType"].as_str() != Some("operating") || sic == COMMODITY_TRUST,
        industry: answer["sicDescription"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(String::from),
        newest: newest.map(String::from),
    }
}

fn is_report(form: &str) -> bool {
    ["10-Q", "10-K", "20-F", "40-F"]
        .iter()
        .any(|kind| form.starts_with(kind))
}

fn parse_8k_items(value: &Value) -> Vec<String> {
    match value {
        Value::Array(arr) => arr
            .iter()
            .filter_map(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect(),
        Value::String(s) => s
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(String::from)
            .collect(),
        _ => Vec::new(),
    }
}

fn filings_8k(cik: u64, answer: &Value) -> Vec<Filing8k> {
    let recent = &answer["filings"]["recent"];
    let Some(forms) = recent["form"].as_array() else {
        return Vec::new();
    };
    let accessions = recent["accessionNumber"].as_array();
    let dates = recent["filingDate"].as_array();
    let items_col = recent["items"].as_array();
    let docs = recent["primaryDocument"].as_array();

    let mut out = Vec::new();
    for (idx, form) in forms.iter().enumerate() {
        let Some(form) = form.as_str() else {
            continue;
        };
        if !matches!(form, "8-K" | "8-K/A") {
            continue;
        }
        let Some(filing_date) = dates
            .and_then(|a| a.get(idx))
            .and_then(Value::as_str)
            .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
        else {
            continue;
        };
        let Some(accession_number) = accessions
            .and_then(|a| a.get(idx))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        else {
            continue;
        };
        let primary_document = docs
            .and_then(|a| a.get(idx))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let items = items_col
            .and_then(|a| a.get(idx))
            .map(parse_8k_items)
            .unwrap_or_default();
        let acc_no_dashes = accession_number.replace('-', "");
        let url = if primary_document.is_empty() {
            format!(
                "https://www.sec.gov/Archives/edgar/data/{cik}/{acc_no_dashes}/{accession_number}-index.htm"
            )
        } else {
            format!(
                "https://www.sec.gov/Archives/edgar/data/{cik}/{acc_no_dashes}/{primary_document}"
            )
        };
        out.push(Filing8k {
            accession_number: accession_number.to_string(),
            filing_date,
            items,
            primary_document,
            url,
        });
    }
    out
}

/// One figure for one period.
struct Fact {
    start: Option<NaiveDate>,
    end: NaiveDate,
    filed: NaiveDate,
    /// It corrects an earlier filing.
    amended: bool,
    /// The number of the filing.
    filing: String,
    value: Decimal,
}

/// A number with all the digits that it was sent with.
fn amount(value: &Value) -> Option<Decimal> {
    let text = value.as_number()?.to_string();
    Decimal::from_str(&text)
        .or_else(|_| Decimal::from_scientific(&text))
        .ok()
}

fn facts(answer: &Value, family: &str, name: &str, unit: &str) -> Vec<Fact> {
    let day = |fact: &Value, key: &str| fact[key].as_str()?.parse().ok();
    let found = answer["facts"][family][name]["units"][unit]
        .as_array()
        .into_iter()
        .flatten();
    found
        .filter_map(|fact| {
            Some(Fact {
                start: day(fact, "start"),
                end: day(fact, "end")?,
                filed: day(fact, "filed")?,
                amended: fact["form"].as_str().is_some_and(|f| f.ends_with("/A")),
                filing: fact["accn"].as_str().unwrap_or_default().into(),
                value: amount(&fact["val"])?,
            })
        })
        .collect()
}

/// What was known of one name on a day: for each period the value that was filed last.
type Known = BTreeMap<(Option<NaiveDate>, NaiveDate), Decimal>;

fn known(facts: &[Fact], on: NaiveDate) -> Known {
    let mut filed: Vec<&Fact> = facts.iter().filter(|fact| fact.filed <= on).collect();
    filed.sort_by_key(|fact| (fact.filed, fact.amended, fact.filing.as_str()));
    filed
        .into_iter()
        .map(|fact| ((fact.start, fact.end), fact.value))
        .collect()
}

fn days(from: NaiveDate, to: NaiveDate) -> i64 {
    (to - from).num_days()
}

/// Weeks do not fill a year, so the same quarter can end some days earlier or later.
const SLACK: i64 = 10;

fn near(a: NaiveDate, b: NaiveDate) -> bool {
    days(a, b).abs() <= SLACK
}

/// The sum of the four quarters that end around `end`.
fn year_to(known: &Known, end: NaiveDate) -> Option<Decimal> {
    let periods = || {
        let all = known
            .iter()
            .filter_map(|((start, end), value)| Some(((*start)?, *end, *value)));
        all.filter(|(start, end, _)| days(*start, *end) > 0)
    };
    let is_year = |start, end| (350..=380).contains(&days(start, end));
    let ends_here = || periods().filter(|(_, e, _)| near(*e, end));
    if let Some((.., value)) = ends_here().find(|(s, e, _)| is_year(*s, *e)) {
        return Some(value);
    }
    // The year before, with this year's part in the place of the same part of that year.
    let part = ends_here()
        .filter(|(s, e, _)| days(*s, *e) < 300)
        .min_by_key(|(s, ..)| *s);
    if let Some((start, part_end, value)) = part
        && let Some((year_start, _, year)) =
            periods().find(|(s, e, _)| is_year(*s, *e) && near(*e, start))
        && let Some((.., same_part)) = periods().find(|(s, e, _)| {
            near(*s, year_start) && (days(*s, *e) - days(start, part_end)).abs() <= SLACK
        })
    {
        return year.checked_sub(same_part)?.checked_add(value);
    }
    // Four quarters, one after the other.
    let (mut sum, mut next) = (Decimal::ZERO, end);
    for _ in 0..4 {
        let quarter =
            periods().find(|(s, e, _)| near(*e, next) && (80..=100).contains(&days(*s, *e)));
        let (start, _, value) = quarter?;
        sum = sum.checked_add(value)?;
        next = start - Days::new(1);
    }
    Some(sum)
}

/// This year and the one before, up to `end`.
fn two_years(known: &Known, end: NaiveDate) -> Option<(Decimal, Decimal)> {
    let before = end.checked_sub_days(Days::new(365))?;
    Some((year_to(known, end)?, year_to(known, before)?))
}

/// By which part `now` is above `before`. From a loss there is no such part.
fn growth((now, before): (Decimal, Decimal)) -> Option<Decimal> {
    let times = now.checked_div(before).filter(|_| before > Decimal::ZERO)?;
    times.checked_sub(Decimal::ONE)
}

/// What was there on the day `end`.
fn on_day(known: &Known, end: NaiveDate) -> Option<Decimal> {
    known.get(&(None, end)).copied()
}

fn reports(answer: &Value) -> Vec<Report> {
    let gaap = |names: &[&str]| -> Vec<Vec<Fact>> {
        names
            .iter()
            .map(|name| facts(answer, "us-gaap", name, "USD"))
            .collect()
    };
    let (revenue, income, equity) = (gaap(&REVENUE), gaap(&INCOME), gaap(&EQUITY));
    let (ebit, assets, current_liab) = (
        gaap(&OPERATING_INCOME),
        gaap(&ASSETS),
        gaap(&CURRENT_LIABILITIES),
    );
    let (debt, short) = (gaap(&DEBT), gaap(&SHORT_DEBT));
    let parts = gaap(&[DEBT_LATER, DEBT_SOON]);
    let shares = facts(
        answer,
        "dei",
        "EntityCommonStockSharesOutstanding",
        "shares",
    );
    // Debt has no say in which period is the newest: one amount of a later day would leave all else of it unknown.
    let of_periods = || [&revenue, &income, &equity].into_iter().flatten().flatten();
    // A correction can change one of them only.
    let all = [
        &revenue,
        &income,
        &equity,
        &ebit,
        &assets,
        &current_liab,
        &debt,
        &short,
        &parts,
    ];
    let all = || all.into_iter().flatten().flatten().chain(&shares);
    let mut filings: BTreeMap<NaiveDate, BTreeSet<String>> = BTreeMap::new();
    for fact in all() {
        let of_day = filings.entry(fact.filed).or_default();
        of_day.insert(fact.filing.clone());
    }
    let mut reports: Vec<Report> = Vec::new();
    for (filed, filings) in filings {
        let Some(period_end) = of_periods()
            .filter(|f| f.filed <= filed)
            .map(|f| f.end)
            .max()
        else {
            continue;
        };
        // A number of shares alone does not make the figures of long ago new.
        if days(period_end, filed) > 400 {
            continue;
        }
        let at =
            |facts: &[Vec<Fact>]| -> Vec<Known> { facts.iter().map(|f| known(f, filed)).collect() };
        let first = |facts: &[Vec<Fact>]| at(facts).iter().find_map(|k| on_day(k, period_end));
        let (income, ebit, parts) = (at(&income), at(&ebit), at(&parts));
        let capital_employed = first(&assets)
            .zip(first(&current_liab))
            .and_then(|(a, l)| a.checked_sub(l))
            .filter(|c| *c > Decimal::ZERO);
        let roce = year_to(&ebit[0], period_end)
            .zip(capital_employed)
            .and_then(|(op, cap)| op.checked_div(cap));
        let long = first(&debt)
            .or_else(|| on_day(&parts[0], period_end)?.checked_add(on_day(&parts[1], period_end)?));
        let count = shares
            .iter()
            .filter(|f| f.filed <= filed && days(f.end, filed) <= 200);
        // A later filing can correct the number of a day. Two numbers for one day in the same filing are two classes.
        let of = |f: &Fact| (f.end, f.filed, f.amended, f.filing.clone());
        let newest = count.clone().map(of).max();
        let counts: BTreeSet<Decimal> = count
            .filter(|f| Some(of(f)) == newest)
            .map(|f| f.value)
            .collect();
        let count = match (newest, counts.first(), counts.len()) {
            (Some((day, ..)), Some(count), 1) => Some((day, *count)),
            _ => None,
        };
        reports.push(Report {
            filed,
            filings,
            period_end,
            revenue_growth: at(&revenue)
                .iter()
                .find_map(|k| two_years(k, period_end))
                .and_then(growth),
            earnings_growth: two_years(&income[0], period_end).and_then(growth),
            net_income: year_to(&income[0], period_end),
            equity: first(&equity),
            debt: long.and_then(|long| long.checked_add(first(&short).unwrap_or_default())),
            roce,
            shares: count.filter(|(_, count)| *count > Decimal::ZERO),
        });
    }
    reports
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use serde_json::json;
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn day(text: &str) -> NaiveDate {
        text.parse().unwrap()
    }

    /// One reported value: `start` is empty for what was there on a day.
    fn fact(start: &str, end: &str, filed: &str, value: f64) -> Value {
        let mut fact = json!({ "end": end, "filed": filed, "val": value, "form": "10-Q" });
        if !start.is_empty() {
            fact["start"] = start.into();
        }
        fact
    }

    fn answer(names: &[(&str, Vec<Value>)], shares: Vec<Value>) -> Value {
        let mut gaap = serde_json::Map::new();
        for (name, facts) in names {
            gaap.insert((*name).into(), json!({ "units": { "USD": facts } }));
        }
        let shares =
            json!({ "EntityCommonStockSharesOutstanding": { "units": { "shares": shares } } });
        json!({ "facts": { "us-gaap": gaap, "dei": shares } })
    }

    /// Quarters as companies report them: three by themselves and with the year so far, and the fourth only as part
    /// of the year. Each is filed 30 days after its end.
    fn quarters(values: [[f64; 4]; 3]) -> Vec<Value> {
        let ends = ["03-31", "06-30", "09-30", "12-31"];
        let starts = ["01-01", "04-01", "07-01", "10-01"];
        let filed = |year: i32, n: usize| match n {
            0 => format!("{year}-04-30"),
            1 => format!("{year}-07-30"),
            2 => format!("{year}-10-30"),
            _ => format!("{}-01-30", year + 1),
        };
        let mut facts = Vec::new();
        for (year, values) in (2023..).zip(values) {
            for n in 0..4 {
                let (end, filed) = (format!("{year}-{}", ends[n]), filed(year, n));
                let so_far: f64 = values[..=n].iter().sum();
                facts.push(fact(&format!("{year}-01-01"), &end, &filed, so_far));
                if n < 3 {
                    facts.push(fact(
                        &format!("{year}-{}", starts[n]),
                        &end,
                        &filed,
                        values[n],
                    ));
                }
            }
        }
        facts
    }

    fn on(reports: &[Report], filed: &str) -> Report {
        reports
            .iter()
            .find(|r| r.filed == day(filed))
            .unwrap()
            .clone()
    }

    const YEARS: [[f64; 4]; 3] = [
        [10.0; 4],
        [10.0, 12.0, 14.0, 16.0],
        [20.0, 20.0, 20.0, 20.0],
    ];

    #[test]
    fn the_last_four_quarters_are_put_together_from_what_was_filed() {
        let answer = answer(
            &[
                ("Revenues", quarters(YEARS)),
                ("NetIncomeLoss", quarters(YEARS)),
            ],
            vec![],
        );
        let reports = reports(&answer);
        // The whole year 2024 against 2023: 52 against 40.
        let year = on(&reports, "2025-01-30");
        assert_eq!(
            (year.period_end, year.net_income),
            (day("2024-12-31"), Some(dec!(52)))
        );
        assert_eq!(year.revenue_growth, Some(dec!(0.3)));
        // Up to June 2025: 14 + 16 + 20 + 20, against 10 + 10 + 10 + 12.
        let summer = on(&reports, "2025-07-30");
        assert_eq!(summer.net_income, Some(dec!(70)));
        assert_eq!(
            summer.earnings_growth,
            Some(dec!(70) / dec!(42) - Decimal::ONE)
        );
        // At the start there is no year before.
        let first = on(&reports, "2024-01-30");
        assert_eq!(
            (first.net_income, first.earnings_growth),
            (Some(dec!(40)), None)
        );
        assert_eq!(on(&reports, "2023-10-30").net_income, None);
    }

    #[test]
    fn a_correction_counts_from_the_day_it_was_filed() {
        let mut income = quarters(YEARS);
        income.push(fact("2024-01-01", "2024-12-31", "2025-06-15", 30.0));
        let reports = reports(&answer(&[("NetIncomeLoss", income)], vec![]));
        assert_eq!(on(&reports, "2025-01-30").net_income, Some(dec!(52)));
        // The year is corrected, and the quarters since then are not: 30 - 10 + 20.
        assert_eq!(on(&reports, "2025-06-15").net_income, Some(dec!(40)));
    }

    #[test]
    fn a_name_that_is_no_longer_used_is_not_taken_for_today() {
        let old: Vec<Value> = quarters(YEARS).into_iter().take(13).collect();
        let names = [("Revenues", old), ("NetIncomeLoss", quarters(YEARS))];
        let reports = reports(&answer(&names, vec![]));
        assert!(on(&reports, "2024-10-30").net_income.is_some());
        assert!(on(&reports, "2025-01-30").earnings_growth.is_some());
        assert_eq!(on(&reports, "2025-01-30").revenue_growth, None);
    }

    #[test]
    fn growth_from_a_loss_is_no_number() {
        let values = [[-10.0; 4], [10.0; 4], [20.0; 4]];
        let reports = reports(&answer(&[("NetIncomeLoss", quarters(values))], vec![]));
        assert_eq!(on(&reports, "2025-01-30").earnings_growth, None);
        assert_eq!(on(&reports, "2026-01-30").earnings_growth, Some(dec!(1)));
    }

    #[test]
    fn debt_needs_both_of_its_parts() {
        let at = |value| vec![fact("", "2025-03-31", "2025-04-30", value)];
        let debt = |names: &[(&str, f64)]| {
            let mut all = vec![("StockholdersEquity", at(50.0))];
            all.extend(names.iter().map(|(name, value)| (*name, at(*value))));
            let report = on(&reports(&answer(&all, vec![])), "2025-04-30");
            assert_eq!(report.equity, Some(dec!(50)));
            report.debt
        };
        assert_eq!(debt(&[]), None);
        assert_eq!(debt(&[("LongTermDebt", 30.0)]), Some(dec!(30)));
        assert_eq!(debt(&[("LongTermDebtNoncurrent", 20.0)]), None);
        let parts = [
            ("LongTermDebtNoncurrent", 20.0),
            ("LongTermDebtCurrent", 5.0),
        ];
        assert_eq!(debt(&parts), Some(dec!(25)));
        assert_eq!(
            debt(&[("LongTermDebt", 30.0), ("CommercialPaper", 4.0)]),
            Some(dec!(34))
        );
    }

    #[test]
    fn the_number_of_shares_is_left_out_when_there_are_several_classes() {
        let equity = vec![fact("", "2025-03-31", "2025-04-30", 50.0)];
        let shares = |counts: Vec<Value>| {
            let answer = answer(&[("StockholdersEquity", equity.clone())], counts);
            on(&reports(&answer), "2025-04-30").shares
        };
        let count = |end: &str, value| fact("", end, "2025-04-30", value);
        assert_eq!(
            shares(vec![count("2025-04-20", 7.0)]),
            Some((day("2025-04-20"), dec!(7)))
        );
        assert_eq!(
            shares(vec![count("2025-04-20", 7.0), count("2025-04-20", 8.0)]),
            None
        );
        // A later filing corrects it, and until then the first number counts.
        let corrected = vec![
            count("2025-04-20", 30.0),
            fact("", "2025-04-20", "2025-06-01", 31.0),
        ];
        let mut both = equity.clone();
        both.push(fact("", "2025-03-31", "2025-06-01", 50.0));
        let corrected = reports(&answer(&[("StockholdersEquity", both)], corrected));
        let of = |filed: &str| on(&corrected, filed).shares.map(|(_, count)| count);
        assert_eq!(of("2025-04-30"), Some(dec!(30)));
        assert_eq!(of("2025-06-01"), Some(dec!(31)));
        // From long ago, as for a company that began to have several classes.
        assert_eq!(
            shares(vec![fact("", "2020-04-20", "2020-04-30", 7.0)]),
            None
        );
    }

    #[test]
    fn funds_are_told_from_companies() {
        let of = |kind: &str, sic: &str| {
            filer(
                &json!({ "entityType": kind, "sic": sic, "sicDescription": "Made up", "filings": { "recent": {
                "form": ["8-K", "10-Q/A", "10-K"], "accessionNumber": ["1", "2", "3"] } } }),
            )
        };
        assert!(!of("operating", "3571").fund);
        assert!(of("other", "").fund && of("investment", "").fund && of("operating", "6221").fund);
        assert_eq!(of("operating", "1").newest.as_deref(), Some("2"));
    }

    #[test]
    fn a_contact_has_to_lead_to_somebody() {
        assert_eq!(
            check_contact(" Jo Doe jo@example.com "),
            Ok("Jo Doe jo@example.com")
        );
        assert!(check_contact("https://example.com/me").is_ok());
        for wrong in ["", "Jo Doe", "jo@example.com\r\nX: y", "jö@example.com"] {
            assert!(check_contact(wrong).is_err(), "{wrong:?}");
        }
    }

    /// Answers each path once more than it is asked, and keeps the requests.
    async fn server(
        answer: impl Fn(&str) -> (u16, Value) + Send + Sync + 'static,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = vec![0; 8192];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let path = request.split(' ').nth(1).unwrap_or_default().to_string();
                log.lock().unwrap().push(request);
                let (status, body) = answer(&path);
                let mut packed =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
                packed.write_all(body.to_string().as_bytes()).unwrap();
                let packed = packed.finish().unwrap();
                let head = format!(
                    "HTTP/1.1 {status} X\r\ncontent-encoding: gzip\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    packed.len()
                );
                let _ = socket.write_all(&[head.as_bytes(), &packed].concat()).await;
            }
        });
        (url, seen)
    }

    #[tokio::test]
    async fn every_request_says_who_asks() {
        let (url, seen) = server(|path| match path {
            "/files/company_tickers_exchange.json" => (
                200,
                json!({ "fields": ["cik", "name", "ticker", "exchange"],
                    "data": [[12, "Made Up Inc.", "made", "NYSE"], [13, "No Symbol", null, null]] }),
            ),
            "/submissions/CIK0000000012.json" => (403, json!({})),
            "/submissions/CIK0000000013.json" => (429, json!({})),
            _ => (404, json!({})),
        })
        .await;
        let edgar = Edgar::with_base_urls("Jo jo@example.com", &url, &url).unwrap();
        let found = edgar.companies().await.unwrap();
        assert_eq!(
            found,
            [Company {
                cik: 12,
                symbol: "MADE".into()
            }]
        );
        assert!(matches!(
            edgar.filer(12).await,
            Err(VenueError::Rejected { .. })
        ));
        assert!(matches!(
            edgar.filer(13).await,
            Err(VenueError::RateLimited { .. })
        ));
        // A fund has no figures at all.
        assert_eq!(edgar.reports(12).await.unwrap(), []);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 4);
        for request in seen.iter() {
            assert!(
                request.contains("user-agent: stockwise/0.9 Jo jo@example.com\r\n"),
                "{request}"
            );
        }
    }

    #[test]
    fn amounts_keep_all_their_digits() {
        let read = |text: &str| amount(&serde_json::from_str(text).unwrap());
        assert_eq!(read("9007199254740993"), Some(dec!(9007199254740993)));
        assert_eq!(read("0.1"), Some(dec!(0.1)));
        assert_eq!(read("-2.5e3"), Some(dec!(-2500)));
        assert_eq!(read("\"7\""), None);
    }

    #[test]
    fn a_correction_of_one_figure_counts_too() {
        let equity = |filed: &str| fact("", "2025-03-31", filed, 50.0);
        let debt = |filed: &str, value| fact("", "2025-03-31", filed, value);
        let names = [
            ("StockholdersEquity", vec![equity("2025-04-30")]),
            (
                "LongTermDebt",
                vec![debt("2025-04-30", 30.0), debt("2025-06-15", 20.0)],
            ),
        ];
        let count = |filed: &str, value| fact("", "2025-04-20", filed, value);
        // Two years later there is only a new number of shares.
        let late = fact("", "2027-04-20", "2027-04-30", 9.0);
        let shares = vec![count("2025-04-30", 7.0), count("2025-07-01", 8.0), late];
        let reports = reports(&answer(&names, shares));
        let filed: Vec<String> = reports.iter().map(|r| r.filed.to_string()).collect();
        assert_eq!(filed, ["2025-04-30", "2025-06-15", "2025-07-01"]);
        let debt: Vec<_> = reports.iter().map(|r| r.debt).collect();
        assert_eq!(debt, [Some(dec!(30)), Some(dec!(20)), Some(dec!(20))]);
        let counts = reports.iter().map(|r| r.shares.map(|(_, count)| count));
        let counts: Vec<_> = counts.collect();
        assert_eq!(counts, [Some(dec!(7)), Some(dec!(7)), Some(dec!(8))]);
        assert!(reports.iter().all(|r| r.period_end == day("2025-03-31")));
    }

    #[test]
    fn a_debt_of_a_later_day_makes_no_newer_period() {
        let equity = vec![fact("", "2025-03-31", "2025-04-30", 50.0)];
        let debt = vec![
            fact("", "2025-03-31", "2025-04-30", 30.0),
            fact("", "2025-04-15", "2025-04-30", 35.0),
        ];
        let names = [("StockholdersEquity", equity), ("LongTermDebt", debt)];
        let found = reports(&answer(&names, vec![]));
        let newest = on(&found, "2025-04-30");
        assert_eq!(newest.period_end, day("2025-03-31"));
        assert_eq!(
            (newest.equity, newest.debt),
            (Some(dec!(50)), Some(dec!(30)))
        );
    }

    #[test]
    fn commercial_paper_is_not_counted_twice() {
        let at = |value| vec![fact("", "2025-03-31", "2025-04-30", value)];
        let mut all = vec![
            ("StockholdersEquity", at(50.0)),
            ("LongTermDebt", at(30.0)),
            ("ShortTermBorrowings", at(7.0)),
            ("CommercialPaper", at(4.0)),
        ];
        assert_eq!(
            on(&reports(&answer(&all, vec![])), "2025-04-30").debt,
            Some(dec!(37))
        );
        // Without the total there is only the paper.
        all.remove(2);
        assert_eq!(
            on(&reports(&answer(&all, vec![])), "2025-04-30").debt,
            Some(dec!(34))
        );
    }

    #[test]
    fn filings_updating_only_debt_or_shares_are_kept() {
        let equity = vec![fact("", "2025-03-31", "2025-04-30", 50.0)];
        let debt = vec![
            fact("", "2025-03-31", "2025-04-30", 30.0),
            fact("", "2025-03-31", "2025-05-15", 20.0),
        ];
        let shares = vec![
            fact("", "2025-04-20", "2025-04-30", 10.0),
            fact("", "2025-04-20", "2025-06-01", 12.0),
        ];
        let found = reports(&answer(
            &[("StockholdersEquity", equity), ("LongTermDebt", debt)],
            shares,
        ));
        assert_eq!(on(&found, "2025-05-15").debt, Some(dec!(20)));
        assert_eq!(
            on(&found, "2025-06-01").shares,
            Some((day("2025-04-20"), dec!(12)))
        );
        assert_eq!(on(&found, "2025-06-01").period_end, day("2025-03-31"));
    }

    #[test]
    fn same_day_ties_prefer_amendment_then_higher_accn() {
        let equity = vec![
            json!({ "end": "2025-03-31", "filed": "2025-04-30", "val": 99.0, "form": "10-Q/A", "accn": "0001" }),
            json!({ "end": "2025-03-31", "filed": "2025-04-30", "val": 10.0, "form": "10-Q", "accn": "0009" }),
        ];
        let found = reports(&answer(&[("StockholdersEquity", equity)], vec![]));
        assert_eq!(on(&found, "2025-04-30").equity, Some(dec!(99)));

        let by_accn = vec![
            json!({ "end": "2025-03-31", "filed": "2025-04-30", "val": 42.0, "form": "10-Q", "accn": "0002" }),
            json!({ "end": "2025-03-31", "filed": "2025-04-30", "val": 11.0, "form": "10-Q", "accn": "0001" }),
        ];
        let found = reports(&answer(&[("StockholdersEquity", by_accn)], vec![]));
        assert_eq!(on(&found, "2025-04-30").equity, Some(dec!(42)));
    }

    #[test]
    fn body_size_limit_rejects_oversized_raw_and_gzip_payloads() {
        let raw = br#"{"a":123456789}"#;
        assert!(parse_body(raw, false, 8).is_err());
        assert_eq!(parse_body(raw, false, 64).unwrap()["a"], 123456789);
        let mut packed = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        packed.write_all(raw).unwrap();
        let packed = packed.finish().unwrap();
        assert!(parse_body(&packed, true, 8).is_err());
        assert_eq!(parse_body(&packed, true, 64).unwrap()["a"], 123456789);
    }

    #[tokio::test]
    async fn content_encoding_gzip_is_case_insensitive() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = vec![0; 4096];
                let _ = socket.read(&mut buf).await;
                let body = json!({
                    "fields": ["cik", "name", "ticker", "exchange"],
                    "data": [[7, "Case Inc.", "CASE", "NYSE"]]
                });
                let mut packed =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
                packed.write_all(body.to_string().as_bytes()).unwrap();
                let packed = packed.finish().unwrap();
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Encoding: GZIP\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    packed.len()
                );
                let _ = socket.write_all(&[head.as_bytes(), &packed].concat()).await;
            }
        });
        let edgar = Edgar::with_base_urls("Jo jo@example.com", &url, &url).unwrap();
        let found = edgar.companies().await.unwrap();
        assert_eq!(found[0].symbol, "CASE");
    }

    #[test]
    fn roce_uses_trailing_operating_income_and_positive_capital_employed() {
        let answer = answer(
            &[
                ("NetIncomeLoss", quarters(YEARS)),
                ("OperatingIncomeLoss", quarters(YEARS)),
                (
                    "Assets",
                    vec![
                        fact("", "2024-12-31", "2025-01-30", 300.0),
                        fact("", "2025-06-30", "2025-07-30", 100.0),
                    ],
                ),
                (
                    "LiabilitiesCurrent",
                    vec![
                        fact("", "2024-12-31", "2025-01-30", 40.0),
                        fact("", "2025-06-30", "2025-07-30", 120.0),
                    ],
                ),
            ],
            vec![],
        );
        let reports = reports(&answer);
        // Year 2024 EBIT = 52; capital employed = 300 - 40 = 260 -> 0.2.
        assert_eq!(on(&reports, "2025-01-30").roce, Some(dec!(0.2)));
        // Negative capital employed (100 - 120 = -20) gives no ROCE.
        assert_eq!(on(&reports, "2025-07-30").roce, None);
        // Missing assets/current liabilities gives no ROCE.
        assert_eq!(on(&reports, "2024-10-30").roce, None);
    }
}
