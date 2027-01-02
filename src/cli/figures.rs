//! What the rules of a strategy file know of a company besides its prices: dividends from the price source, and
//! figures of US companies from the SEC.

use crate::cli::error::bail_invalid;
use crate::cli::history::{DAY_NS, clear_progress};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, NaiveDate};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use stockwise_engine::{Figures, Item, Origin, ShareFigures, TomlStrategySpec};
use stockwise_types::{Bar, InstrumentId, Split, private_fs};
use stockwise_vault::{SegmentKind, Vault};
use stockwise_venues::edgar::{Company, Edgar, Filer, Report};
use stockwise_venues::history::{missing, saved_dividends};
use stockwise_venues::{MarketFeed, VenueError, route_venue, venue_label};

mod own;

pub(super) use own::{Own, import, list, path as own_path};

/// The source of the figures as it is shown.
pub(super) const SEC: &str = "SEC EDGAR";
/// The one name that needs no company.
const DIVIDENDS: &str = "dividend_yield";
/// An answer of today is not asked for again.
const FRESH_NS: i64 = 12 * 3_600 * 1_000_000_000;
/// Raised when a file of the cache would be read wrongly.
const FORMAT: u32 = 2;

/// Where figures come from.
pub(super) struct Sources<'a> {
    /// The price source, for splits.
    pub feed: &'a dyn MarketFeed,
    /// Who asks the SEC, from the settings.
    pub edgar: Option<&'a Edgar>,
    /// What the user loaded from files.
    pub own: &'a Own,
    /// Where its answers are kept. They can be asked for again.
    pub cache: Option<PathBuf>,
    pub now_ns: i64,
}

/// What is left to say after [`load`].
#[derive(Debug, Default)]
pub(super) struct Loaded {
    /// Symbols whose dividends are not known for all days.
    pub no_dividends: Vec<InstrumentId>,
    /// Symbols of which no company figure is known, with the reason.
    pub no_figures: Vec<(InstrumentId, String)>,
    /// Those of both for which a source did not answer, so that it can know them at the next try.
    pub no_answer: Vec<InstrumentId>,
    /// What each company does, as far as a source says it.
    pub industries: BTreeMap<InstrumentId, String>,
    /// Companies whose number of shares today is not known, so that neither their worth nor a yield is.
    pub no_size: Vec<(InstrumentId, NoSplits)>,
}

/// Why the splits since a number of shares are not known.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum NoSplits {
    /// The price source did not answer, in words. It can at the next try.
    NoAnswer(String),
    /// The price source does not have the symbol.
    NotThere,
    /// There was one on that day whose ratio is not clear.
    Unclear(NaiveDate),
}

impl std::fmt::Display for NoSplits {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the number of shares today is not known, because ")?;
        match self {
            Self::NoAnswer(why) => write!(
                f,
                "nobody said whether it was split: {why}. Try again later"
            ),
            Self::NotThere => f.write_str("the price source does not know its splits"),
            Self::Unclear(day) => write!(f, "the ratio of its split on {day} is not clear"),
        }
    }
}

/// Why nothing is known of a company.
#[derive(Debug, Clone)]
struct Unknown {
    why: String,
    /// Whether the source did not answer.
    again: bool,
}

impl From<&VenueError> for Unknown {
    fn from(error: &VenueError) -> Self {
        Self {
            why: plain(error),
            again: true,
        }
    }
}

impl From<&str> for Unknown {
    fn from(why: &str) -> Self {
        Self {
            why: why.into(),
            again: false,
        }
    }
}

impl Loaded {
    /// Fail when a basket of `count` symbols that holds `held` cannot be decided on, because a source did not answer. What is
    /// not known meets no condition, so everything would be sold for a connection that is down for an hour.
    pub(super) fn ensure_answers(&self, held: &[InstrumentId], count: usize) -> Result<()> {
        let all = count > 0 && self.no_answer.len() == count;
        let Some(id) = (self.no_answer.iter()).find(|id| all || held.contains(id)) else {
            return Ok(());
        };
        let figures = self.no_figures.iter().find(|(of, _)| of == id);
        let size = self.no_size.iter().find(|(of, _)| of == id);
        let why = (figures.map(|(_, why)| why.clone()))
            .or_else(|| size.map(|(_, why)| why.to_string()))
            .unwrap_or_else(|| "there was no answer".into());
        let of = if all {
            "all symbols".to_string()
        } else {
            format!(
                "{}, which is held,",
                crate::cli::report::short(&id.to_string())
            )
        };
        bail!("the company figures of {of} are not known: {why}. Nothing was decided")
    }

    /// For a test over many days, where no row names the reason.
    pub(super) fn warnings(&self) -> Vec<String> {
        let paid = self.no_dividends.iter().map(|id| {
            format!(
                "the dividends of {id} are not known for all days, so the rules leave it out for a year after each such day"
            )
        });
        let known = (self.no_figures.iter()).map(|(id, why)| {
            format!("no company figures of {id}, so the rules leave it out: {why}")
        });
        let size = self.no_size.iter().map(|(id, why)| {
            format!("the market value of {id} and its yields are not known, so the rules leave it out: {why}")
        });
        paid.chain(known).chain(size).collect()
    }
}

/// Where the answers of the SEC are kept.
pub(super) fn cache() -> Option<PathBuf> {
    // A test must not write to the cache of the person who runs it.
    #[cfg(test)]
    return Some(crate::cli::account::shared("cache/edgar"));
    #[cfg(not(test))]
    stockwise_types::folders::cache_dir().map(|dir| dir.join("edgar"))
}

/// Who asks the SEC. `None` when the settings have no contact.
pub(super) fn edgar(contact: Option<&str>) -> Result<Option<Edgar>> {
    let edgar = contact.map(Edgar::new).transpose();
    edgar.context("cannot ask the SEC for company figures")
}

/// Fail before any download when `spec` needs figures of US companies and nobody said who asks for them.
pub(super) fn check<'a>(
    spec: &TomlStrategySpec,
    ids: impl IntoIterator<Item = &'a InstrumentId>,
    contact: Option<&str>,
    own: &Own,
) -> Result<()> {
    let names = spec.figure_names()?;
    let Some(name) = names.iter().find(|name| **name != DIVIDENDS) else {
        return Ok(());
    };
    if contact.is_none()
        && ids
            .into_iter()
            .any(|id| is_us_company(id) && own.of(id).is_none())
    {
        bail_invalid!(
            "the rules look at {name}. Figures of US companies come from the SEC, which wants to know who asks: put a \
             mail address at the top of your settings, such as sec_contact = \"Your Name you@example.com\". It is sent \
             to the SEC only. Or load a file of your own with `stockwise screen figures import`"
        );
    }
    Ok(())
}

fn is_us_company(id: &InstrumentId) -> bool {
    id.is_us_listing() && !has_no_company(id)
}

/// An index and a coin.
fn has_no_company(id: &InstrumentId) -> bool {
    id.is_crypto_pair() || id.symbol().starts_with('^')
}

/// Give `spec` the figures it looks at, for `shares` with all their bars and the vault these are from.
pub(super) async fn load<'a>(
    spec: TomlStrategySpec,
    kind: SegmentKind,
    shares: impl Iterator<Item = (&'a InstrumentId, &'a [Bar], &'a Vault)>,
    sources: &Sources<'_>,
) -> Result<(TomlStrategySpec, Loaded)> {
    let names = spec.figure_names()?;
    let mut done = Loaded::default();
    if names.is_empty() {
        return Ok((spec, done));
    }
    let shares: Vec<_> = shares.filter(|(id, ..)| !has_no_company(id)).collect();
    let mut figures = Figures::default();
    for (id, bars, vault) in &shares {
        let mut known = ShareFigures::without_dividends();
        if names.contains(&DIVIDENDS) {
            let (paid, complete) = saved_dividends(vault, id, kind, bars)?;
            if let (Some(first), Some(last)) = (bars.first(), bars.last()) {
                let covered = vault.dividend_coverage(id, kind)?;
                let gaps = missing(&covered, first.open_ts_ns, last.open_ts_ns);
                let opens = bars.iter().map(|bar| bar.open_ts_ns);
                let unsure =
                    opens.filter(|ns| gaps.iter().any(|(from, to)| (from..=to).contains(&ns)));
                known = ShareFigures::with_dividends(first.open_ts_ns, &paid)
                    .unsure_on(unsure.collect());
            }
            if !complete || bars.is_empty() {
                done.no_dividends.push((*id).clone());
            }
        }
        figures.insert(id.canonical(), known);
    }
    if names.iter().any(|name| *name != DIVIDENDS) {
        let ids: Vec<&InstrumentId> = shares.iter().map(|(id, ..)| *id).collect();
        // The price times the number of shares needs the splits since that number.
        let sized = ["market_cap", "earnings_yield", "book_yield"];
        let sized = names.iter().any(|name| sized.contains(name));
        add_companies(&mut figures, &ids, sized, sources, &mut done).await;
    }
    Ok((spec.with_figures(figures), done))
}

/// Add what the SEC or the user knows of `ids`, and say in `done` of which nothing is known.
async fn add_companies(
    figures: &mut Figures,
    ids: &[&InstrumentId],
    sized: bool,
    sources: &Sources<'_>,
    done: &mut Loaded,
) {
    let mut list: Option<Result<BTreeMap<String, u64>, Unknown>> = None;
    let counted = ids.len() > 1 && std::io::stderr().is_terminal();
    for (n, id) in ids.iter().enumerate() {
        if counted {
            eprint!("\r\x1b[Kcompany figures: {} of {} ", n + 1, ids.len());
        }
        let Some(known) = figures.get_mut(&id.canonical()) else {
            continue;
        };
        // Never mixed with another source.
        if let Some(own) = sources.own.of(id) {
            own.tell(known);
            if let Some(industry) = &own.industry {
                done.industries.insert(id.canonical(), industry.clone());
            }
            continue;
        }
        let found = if !is_us_company(id) {
            Err("there is no free source for it; load a file with `stockwise screen figures import`".into())
        } else if let Some(edgar) = sources.edgar {
            if list.is_none() {
                list = Some(companies(edgar, sources).await);
            }
            match list.as_ref() {
                Some(Ok(list)) => company(edgar, list, id, sized, sources).await,
                Some(Err(why)) => Err(why.clone()),
                None => Err("the list of companies is missing".into()),
            }
        } else {
            Err("there is no `sec_contact` in the settings".into())
        };
        match found {
            Ok(company) if company.filer.fund => known.set_fund(),
            Ok(company) => {
                add(known, &company);
                if let Some(industry) = company.filer.industry {
                    done.industries.insert(id.canonical(), industry);
                }
                if let Some(Err(why)) = company.splits {
                    known.set_unknown(why.to_string());
                    if matches!(why, NoSplits::NoAnswer(_)) {
                        done.no_answer.push((*id).clone());
                    }
                    done.no_size.push(((*id).clone(), why));
                }
            }
            Err(Unknown { why, again }) => {
                known.set_unknown(why.clone());
                if again {
                    done.no_answer.push((*id).clone());
                }
                done.no_figures.push(((*id).clone(), why));
            }
        }
    }
    if counted {
        clear_progress();
    }
}

/// For each split its day, the new shares and the old ones that they replaced.
type Splits = Vec<(NaiveDate, Decimal, Decimal)>;

/// What is kept of one company.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Kept {
    format: u32,
    /// When the SEC was asked for news.
    asked_ns: i64,
    filer: Filer,
    reports: Vec<Report>,
    /// Splits since the first number of shares. `None` when they were not asked for. Never kept, because the prices know a
    /// split from its first day on.
    #[serde(skip)]
    splits: Option<Result<Splits, NoSplits>>,
}

#[derive(Debug, Serialize, Deserialize)]
struct KeptList {
    format: u32,
    asked_ns: i64,
    companies: Vec<Company>,
}

fn read<T: serde::de::DeserializeOwned>(path: Option<PathBuf>) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path?).ok()?).ok()
}

/// Best effort: without the file it is asked for again.
fn write<T: Serialize>(path: Option<PathBuf>, value: &T) {
    let (Some(path), Ok(text)) = (path, serde_json::to_vec(value)) else {
        return;
    };
    let new = path.with_extension(format!("{}.tmp", std::process::id()));
    let saved = (path.parent().map_or(Ok(()), private_fs::create_dir_all))
        .and_then(|()| private_fs::write(&new, &text))
        .and_then(|()| std::fs::rename(&new, &path));
    if saved.is_err() {
        let _ = std::fs::remove_file(&new);
    }
}

fn file(cache: Option<&Path>, name: &str) -> Option<PathBuf> {
    Some(cache?.join(name))
}

fn plain(error: &VenueError) -> String {
    match error {
        VenueError::Rejected { .. } => {
            "the SEC refused to answer; check `sec_contact` in your settings".into()
        }
        VenueError::RateLimited { .. } => {
            "the SEC has no time for more questions now; try again later".into()
        }
        VenueError::Disconnected(_) | VenueError::Timeout(_) => {
            "the SEC could not be reached".into()
        }
        _ => "the SEC gave no answer that can be used".into(),
    }
}

/// The number of each symbol at the SEC.
async fn companies(edgar: &Edgar, sources: &Sources<'_>) -> Result<BTreeMap<String, u64>, Unknown> {
    let path = file(sources.cache.as_deref(), "companies.json");
    let kept: Option<KeptList> = read(path.clone()).filter(|kept: &KeptList| kept.format == FORMAT);
    let fresh = |kept: &KeptList| (0..7 * DAY_NS).contains(&(sources.now_ns - kept.asked_ns));
    let companies = match kept {
        Some(kept) if fresh(&kept) => kept.companies,
        old => match edgar.companies().await {
            Ok(companies) => {
                let kept = KeptList {
                    format: FORMAT,
                    asked_ns: sources.now_ns,
                    companies,
                };
                write(path, &kept);
                kept.companies
            }
            // A number at the SEC never changes, so an old list is good for all but new symbols.
            Err(error) => old
                .map(|old| old.companies)
                .ok_or_else(|| Unknown::from(&error))?,
        },
    };
    Ok(companies
        .into_iter()
        .map(|one| (one.symbol, one.cik))
        .collect())
}

async fn company(
    edgar: &Edgar,
    list: &BTreeMap<String, u64>,
    id: &InstrumentId,
    sized: bool,
    sources: &Sources<'_>,
) -> Result<Kept, Unknown> {
    let symbol = id.symbol().to_ascii_uppercase().replace('.', "-");
    let cik = *list
        .get(&symbol)
        .ok_or("the SEC's list of symbols does not have it")?;
    let path = file(sources.cache.as_deref(), &format!("{cik}.json"));
    let old: Option<Kept> = read(path.clone()).filter(|kept: &Kept| kept.format == FORMAT);
    let fresh = |kept: &Kept| (0..FRESH_NS).contains(&(sources.now_ns - kept.asked_ns));
    let mut kept = match old {
        Some(old) if fresh(&old) => old,
        old => {
            // A short answer says whether the long one has changed.
            let mut filer = edgar.filer(cik).await.map_err(|e| Unknown::from(&e))?;
            let reports = match old {
                Some(old) if old.filer.newest == filer.newest => old.reports,
                _ if filer.fund => Vec::new(),
                _ => edgar.reports(cik).await.map_err(|e| Unknown::from(&e))?,
            };
            // A filing can be in the list some time before its figures are in the long answer. Without its number the next
            // question does not take it for known, and asks for the long answer again.
            filer.newest = (filer.newest)
                .filter(|number| reports.iter().any(|report| report.filings.contains(number)));
            Kept {
                format: FORMAT,
                asked_ns: sources.now_ns,
                filer,
                reports,
                splits: None,
            }
        }
    };
    let first = kept
        .reports
        .iter()
        .filter_map(|report| report.shares)
        .map(|(day, _)| day)
        .min();
    if let (true, None, Some(first)) = (sized, &kept.splits, first) {
        kept.splits = Some(splits(sources, id, first).await);
    }
    write(path, &kept);
    if !kept.filer.fund && kept.reports.is_empty() {
        return Err("the SEC has no figures of it that can be used".into());
    }
    Ok(kept)
}

/// The splits of `id` since `first`.
async fn splits(
    sources: &Sources<'_>,
    id: &InstrumentId,
    first: NaiveDate,
) -> Result<Splits, NoSplits> {
    let from_ns = i64::from(first.to_epoch_days()) * DAY_NS;
    let history = sources
        .feed
        .fetch_history(id, "1d", from_ns, sources.now_ns)
        .await
        .map_err(|error| match error {
            VenueError::NotFound(_) => NoSplits::NotThere,
            error => NoSplits::NoAnswer(stockwise_venues::sources::plain(
                venue_label(route_venue(id)),
                &error,
            )),
        })?;
    let one = |split: &Split| {
        let day = DateTime::from_timestamp_nanos(split.ex_ns).date_naive();
        let ratio = split.ratio.ok_or(NoSplits::Unclear(day))?;
        let (new, old) = (ratio.new_shares(), ratio.old_shares());
        Ok((day, Decimal::from(new), Decimal::from(old)))
    };
    history.splits.iter().map(one).collect()
}

/// Adjust a share count from `day` to today's share basis, multiplying before dividing so ratios like 1:3 stay exact.
fn split_adjusted(
    day: NaiveDate,
    count: Decimal,
    splits: &[(NaiveDate, Decimal, Decimal)],
) -> Option<Decimal> {
    let mut later = splits.iter().filter(|(split, ..)| *split > day);
    later.try_fold(count, |count, (_, new, old)| {
        count.checked_mul(*new)?.checked_div(*old)
    })
}

/// Add every report of `company` to `known`.
fn add(known: &mut ShareFigures, company: &Kept) {
    for report in &company.reports {
        let origin = Arc::new(Origin {
            source: SEC.into(),
            period_end: Some(report.period_end),
            published: report.filed,
        });
        let equity = report.equity.filter(|equity| *equity > Decimal::ZERO);
        let by_equity = |amount: Option<Decimal>| amount?.checked_div(equity?);
        // In the shares of today, as the saved prices are.
        let shares = report
            .shares
            .zip(company.splits.as_ref().and_then(|s| s.as_ref().ok()))
            .and_then(|((day, count), splits)| split_adjusted(day, count, splits));
        for (item, value) in [
            (Item::RevenueGrowth, report.revenue_growth),
            (Item::EarningsGrowth, report.earnings_growth),
            (Item::Roe, by_equity(report.net_income)),
            (Item::Roce, report.roce),
            (Item::DebtToEquity, by_equity(report.debt)),
            (Item::NetIncome, report.net_income),
            (Item::Equity, report.equity),
            (Item::Shares, shares),
        ] {
            known.add(item, value, &origin);
        }
    }
}

#[cfg(test)]
mod tests;
