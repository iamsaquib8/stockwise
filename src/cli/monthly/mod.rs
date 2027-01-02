//! `stockwise report`: one page a month about real shares, each paper strategy, and the index.

mod page;
mod paper_side;
mod text;
mod watch;

use super::account::{self, Account};
use super::config::WorkspaceConfig;
use super::error::{CliError, bail_invalid};
use super::returns::show::{self, long_day};
use super::{OutputFormat, history, holdings, returns};
use anyhow::{Context, Result};
use chrono::{Datelike, Months, NaiveDate};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use stockwise_engine::PriceList;
use stockwise_engine::benchmark::display_money;
use stockwise_engine::returns::{DayValue, Returns};
use stockwise_engine::verdict::{Judged, Verdict};
use stockwise_types::{Currency, private_fs};
use stockwise_venues::{KeylessRouter, MarketFeed, VenueError};

pub(super) use paper_side::PaperFacts;
pub(super) use stockwise_venues::waiting::strategy_of;

const NOT_KNOWN: &str = "not known";
/// Titles of the two sides.
const REAL: &str = "Your shares";
const PAPER: &str = "Paper strategies";

/// Real and paper money are never in one part, and nothing adds parts up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Real,
    Paper,
}

/// One line of numbers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Row {
    pub(super) label: String,
    pub(super) own: String,
    pub(super) index: String,
}

/// The real shares, or one paper strategy.
#[derive(Debug, Clone)]
pub(super) struct Part {
    pub(super) kind: Kind,
    pub(super) title: String,
    /// Said instead of numbers when there are none.
    pub(super) empty: Option<String>,
    pub(super) index: Option<String>,
    pub(super) rows: Vec<Row>,
    pub(super) so_far: Option<String>,
    pub(super) verdict: Verdict,
    pub(super) why: String,
    pub(super) unsure: Vec<String>,
    pub(super) about: Vec<String>,
    pub(super) json: Value,
    /// The numbers behind a paper strategy. `None` for real shares, and when there are none.
    pub(super) measured: Option<Measured>,
}

/// What a paper strategy did with its own money, next to an index.
#[derive(Debug, Clone)]
pub(super) struct Measured {
    pub(super) returns: Returns,
    pub(super) days: Vec<DayValue>,
    pub(super) currency: Currency,
    pub(super) verdict: Judged,
    /// Market days since it began on which it was on, and off. `None` when that is not known.
    pub(super) on_and_off: Option<(usize, usize)>,
}

pub(super) struct Report {
    /// The first day of the month.
    pub(super) month: NaiveDate,
    /// Whether the month is over.
    pub(super) over: bool,
    pub(super) parts: Vec<Part>,
    /// Whether something is missing that may be there the next time, such as prices without a connection.
    pub(super) outage: bool,
}

/// What became of the page.
#[derive(Debug, PartialEq, Eq)]
enum Saved {
    Written(PathBuf),
    /// The one from before stays, because this report misses something.
    Kept(PathBuf),
}

impl Part {
    /// Say in which paper account it is.
    fn of_account(&mut self, account: &Account) {
        self.title = match &account.name {
            Some(name) => format!("{}, account {name}", self.title),
            None => format!("{}, usual account", self.title),
        };
        self.json["account"] = json!(account.id());
        // What to do about an account that cannot be read has to be done there.
        if let (Some(name), Some(said)) = (&account.name, &mut self.empty) {
            let update = "`stockwise order positions`";
            *said = said.replace(
                update,
                &format!("`stockwise order positions --account {name}`"),
            );
            self.json["note"] = json!(said);
        }
        self.about.push(
            "Each paper account is judged alone, with its own money. They are never added together.".into(),
        );
    }

    /// One without numbers.
    fn empty(kind: Kind, title: String, said: String) -> Self {
        let money = if kind == Kind::Real { "real" } else { "paper" };
        Self {
            kind,
            json: json!({"money": money, "strategy": (kind == Kind::Paper).then_some(&title), "note": said}),
            title,
            empty: Some(said),
            index: None,
            rows: Vec::new(),
            so_far: None,
            verdict: Verdict::TooEarly,
            why: String::new(),
            unsure: Vec::new(),
            about: Vec::new(),
            measured: None,
        }
    }

    /// Whether it is about the paper strategy `name`, in any currency.
    pub(super) fn is_of(&self, name: &str) -> bool {
        let rest = self.title.strip_prefix(name);
        let code = |rest: &str| {
            let code = rest.strip_prefix(" (").and_then(|r| r.strip_suffix(')'));
            code.is_some_and(|c| c.len() == 3 && c.bytes().all(|b| b.is_ascii_uppercase()))
        };
        self.kind == Kind::Paper && rest.is_some_and(|rest| rest.is_empty() || code(rest))
    }
}

/// The month to report on: `typed` as `2026-11`, else the last one that is over.
fn month(typed: Option<&str>, today: NaiveDate) -> Result<NaiveDate> {
    let this = today.with_day(1).context("no such month")?;
    let Some(typed) = typed else {
        let last = this.checked_sub_months(Months::new(1));
        return last.context("no such month");
    };
    let Ok(month) = format!("{}-01", typed.trim()).parse::<NaiveDate>() else {
        bail_invalid!("`{typed}` is no month; write it as 2026-11");
    };
    if month > this {
        bail_invalid!("{typed} is in the future");
    }
    Ok(month)
}

/// `November 2026`, or `December 2026 so far`.
fn month_name(month: NaiveDate, over: bool) -> String {
    let so_far = if over { "" } else { " so far" };
    format!("{}{so_far}", month.format("%B %Y"))
}

/// `text` of an amount without its sign, with the sign of `amount`.
fn signed(amount: Decimal, text: &str) -> String {
    let nothing = text.bytes().all(|b| matches!(b, b'0' | b'.'));
    let sign = if amount < Decimal::ZERO && !nothing {
        "-"
    } else {
        "+"
    };
    format!("{sign}{text}")
}

/// `+1.2%`.
fn percent(change: f64) -> String {
    let text = format!("{:+.1}%", change * 100.0);
    if text == "-0.0%" {
        "+0.0%".into()
    } else {
        text
    }
}

/// The month, the whole time, and the yearly return.
fn rows(r: &Returns, currency: Currency, month: NaiveDate, over: bool) -> Vec<Row> {
    let this = r.month.as_ref().filter(|m| m.from == month);
    let none = if r.as_of < month {
        "no closing price yet"
    } else if r.is_unknown() {
        NOT_KNOWN
    } else {
        "nothing held, or not known"
    };
    let mut rows = vec![Row {
        label: month_name(month, over),
        own: this.map_or_else(
            || none.into(),
            |m| {
                let money = paper_side::change(m.profit, currency);
                format!("{money} ({})", percent(m.change))
            },
        ),
        index: this.and_then(|m| m.index).map_or_else(String::new, percent),
    }];
    if let Some(first) = r.first_day {
        rows.push(Row {
            label: format!("Since {}", long_day(first)),
            own: if r.is_unknown() {
                NOT_KNOWN.into()
            } else {
                paper_side::change(r.profit, currency)
            },
            index: r
                .index
                .as_ref()
                .map_or_else(String::new, |i| paper_side::change(i.profit, currency)),
        });
    }
    rows.push(paper_side::yearly_row(r));
    rows
}

fn month_json(r: &Returns, month: NaiveDate) -> Value {
    r.month
        .as_ref()
        .filter(|m| m.from == month)
        .map_or(Value::Null, |m| {
            json!({
                "from": m.from,
                "to": m.to,
                "profit": paper_side::exact(m.profit),
                "change": m.change,
                "index_change": m.index,
            })
        })
}

/// The real shares. Without imported trades it says how to get them.
async fn real_part(
    feed: &dyn MarketFeed,
    folder: &Path,
    month: NaiveDate,
    end: Option<NaiveDate>,
    now_ns: i64,
    settings_charges: Option<PriceList>,
) -> Result<(Part, bool)> {
    let report = match returns::report(feed, folder, end, now_ns, settings_charges).await {
        Ok(report) => report,
        Err(error) if error.downcast_ref::<CliError>().is_some() => {
            let part = Part::empty(Kind::Real, REAL.into(), format!("{error}."));
            return Ok((part, false));
        }
        Err(error) => return Err(error),
    };
    let r = &report.returns;
    let mut rows = rows(r, Currency::INR, month, end.is_some());
    rows.push(Row {
        label: "Worth at the end, INR".into(),
        own: if r.is_unknown() {
            NOT_KNOWN.into()
        } else {
            display_money(r.value, Currency::INR)
        },
        index: r
            .index
            .as_ref()
            .map_or_else(String::new, |i| display_money(i.value, Currency::INR)),
    });
    let mut unsure: Vec<String> = r
        .left_out
        .iter()
        .map(|l| format!("{} is not in these numbers: {}", l.share, l.why))
        .collect();
    unsure.extend(show::unsure(&report));
    let mut json = show::json(&report);
    json["month"] = month_json(r, month);
    let part = Part {
        kind: Kind::Real,
        title: REAL.into(),
        empty: None,
        index: r.index.as_ref().map(|_| returns::FUND_NAME.into()),
        rows,
        so_far: show::so_far(r, "your shares", "the index fund", Currency::INR),
        verdict: r.verdict.verdict,
        why: r.verdict.why.clone(),
        unsure,
        about: show::about(&report),
        json,
        measured: None,
    };
    Ok((part, report.outage))
}

/// The names of the strategies that `run` started in the paper account at `account`, without those of an account that
/// was removed.
pub(super) fn paper_names(account: &Path) -> Result<std::collections::BTreeSet<String>> {
    Ok(paper_side::read(account)?.runs.names())
}

/// Each strategy in the paper account at `account` up to now, as `report` has them for the month that is not over.
/// Also whether something is missing that may be there the next time.
pub(super) async fn strategies(
    feed: &dyn MarketFeed,
    account: &Path,
    now_ns: i64,
) -> Result<(Vec<Part>, bool)> {
    let month = watch::day_of(now_ns).with_day(1).context("no such month")?;
    paper_side::parts(feed, &paper_side::read(account)?, month, None, now_ns).await
}

/// Add the parts of one side. When its prices cannot be had now, a part without numbers says so, and `down` keeps
/// the failure. Returns whether something is missing that may be there the next time.
fn add(
    parts: &mut Vec<Part>,
    side: Result<(Vec<Part>, bool)>,
    (kind, title): (Kind, &str),
    down: &mut Option<anyhow::Error>,
) -> Result<bool> {
    match side {
        Ok((side, outage)) => {
            parts.extend(side);
            Ok(outage)
        }
        Err(error) if error.chain().any(|e| e.is::<VenueError>()) => {
            let said = format!("{error:#}. Run this again later.");
            parts.push(Part::empty(kind, title.into(), said));
            down.get_or_insert(error);
            Ok(true)
        }
        Err(error) => Err(error),
    }
}

/// A paper account and what is in it. Without a name when there is only the usual one.
pub(super) type Paper<'a> = (Option<&'a Account>, &'a Result<PaperFacts>);

pub(super) async fn build(
    feed: &dyn MarketFeed,
    holdings: &Path,
    papers: &[Paper<'_>],
    month: NaiveDate,
    now_ns: i64,
    settings_charges: Option<PriceList>,
) -> Result<Report> {
    let next = month.checked_add_months(Months::new(1));
    let last = next.and_then(|d| d.pred_opt()).context("no such month")?;
    // The day in UTC ends after the market in New York, and long after the one in India.
    let end = Some(last).filter(|last| *last < watch::day_of(now_ns));
    let mut down = None;
    let mut parts = Vec::new();
    let real = real_part(feed, holdings, month, end, now_ns, settings_charges).await;
    let real = real.map(|(part, outage)| (vec![part], outage));
    let mut outage = add(&mut parts, real, (Kind::Real, REAL), &mut down)?;
    let none = |said: String| Part::empty(Kind::Paper, PAPER.into(), said);
    let before = parts.len();
    for (account, paper) in papers {
        let first = parts.len();
        match paper {
            Err(error) => {
                outage = true;
                parts.push(none(format!(
                    "The paper account cannot be read: {error:#}."
                )));
            }
            Ok(facts) => {
                let strategies = paper_side::parts(feed, facts, month, end, now_ns).await;
                outage |= add(&mut parts, strategies, (Kind::Paper, PAPER), &mut down)?;
            }
        }
        if let Some(account) = account {
            for part in &mut parts[first..] {
                part.of_account(account);
            }
        }
    }
    if parts.len() == before {
        parts.push(none(
            "No strategy had begun by then. `stockwise run` starts one with paper money.".into(),
        ));
    }
    // With numbers on one side the page is worth having. With none, the failure is the answer.
    if let Some(error) = down.filter(|_| parts.iter().all(|p| p.empty.is_some())) {
        return Err(error);
    }
    Ok(Report {
        month,
        over: end.is_some(),
        parts,
        outage,
    })
}

impl Report {
    fn title(&self) -> String {
        month_name(self.month, self.over)
    }

    /// How the numbers are made, each sentence once.
    fn about(&self) -> Vec<&str> {
        let mut about: Vec<&str> = Vec::new();
        for line in self.parts.iter().flat_map(|p| &p.about) {
            if !about.contains(&line.as_str()) {
                about.push(line);
            }
        }
        // Said last, once for the whole page.
        about.retain(|line| !line.contains("record of the past"));
        about.push(
            "The percent of a month is what a rupee or dollar made while it was in, so it can go down when the money \
             went up, after a large late buy.",
        );
        about.push("Paper orders that you or an AI app placed are not on this page, only those of strategies.");
        about.push(
            "Prices, dividends and splits are Yahoo's, and those of crypto are from Binance and Coinbase. This is a \
             record of the past, not advice. Real and paper money are never added together.",
        );
        about
    }
}

fn json(report: &Report, daily: bool) -> Value {
    let of = |kind| report.parts.iter().filter(move |p| p.kind == kind);
    let paper = |part: &Part| {
        let mut json = part.json.clone();
        if let Some(measured) = part.measured.as_ref().filter(|_| daily) {
            json["days"] = measured.days.iter().map(show::day_json).collect();
        }
        json
    };
    json!({
        "month": report.month.format("%Y-%m").to_string(),
        "over": report.over,
        "real": of(Kind::Real).next().map(|p| &p.json),
        "paper": of(Kind::Paper).map(paper).collect::<Vec<_>>(),
        "about": report.about(),
    })
}

/// Save the page in `folder`, readable only by the user. One that misses something does not replace one that did not,
/// and one about a single paper account, `only`, has a name of its own.
fn save(report: &Report, folder: &Path, only: Option<&str>) -> Result<Saved> {
    let only = only.map(|name| format!("-{name}")).unwrap_or_default();
    let path = folder.join(format!("{}{only}.html", report.month.format("%Y-%m")));
    let good = || std::fs::read_to_string(&path).is_ok_and(|old| !old.contains(page::INCOMPLETE));
    if report.outage && good() {
        return Ok(Saved::Kept(path));
    }
    let new = path.with_extension(format!("{}.tmp", std::process::id()));
    private_fs::create_dir_all(folder)
        .and_then(|()| private_fs::write(&new, page::page(report).as_bytes()))
        .and_then(|()| std::fs::rename(&new, &path))
        .with_context(|| format!("cannot save {}", path.display()))?;
    Ok(Saved::Written(path))
}

/// `stockwise report`.
pub(super) async fn run(
    typed: Option<&str>,
    open: bool,
    daily: bool,
    cfg: &WorkspaceConfig,
    format: OutputFormat,
) -> Result<()> {
    if format == OutputFormat::Csv {
        bail_invalid!("`report` has no CSV output; use `--json`");
    }
    if daily && format != OutputFormat::Json {
        bail_invalid!("`--daily` has a place in the JSON output only; add `--json`");
    }
    let now_ns = history::now_ns();
    let month = month(typed, watch::day_of(now_ns))?;
    let several = account::all()?.len() > 1;
    let accounts = account::shown()?;
    let facts: Vec<_> = accounts.iter().map(|a| paper_side::read(&a.path)).collect();
    let named = accounts.iter().map(|a| several.then_some(a));
    let papers: Vec<Paper<'_>> = named.zip(&facts).collect();
    let feed = KeylessRouter::new().context("failed to initialize the price feed")?;
    let charges = returns::named_price_list(cfg.charges);
    let folder = holdings::folder()?;
    let report = build(&feed, &folder, &papers, month, now_ns, charges).await?;
    if format == OutputFormat::Json {
        println!("{}", serde_json::to_string_pretty(&json(&report, daily))?);
        return Ok(());
    }
    print!("{}", text::text(&report));
    let page = match save(
        &report,
        &account::shared("reports"),
        account::label().filter(|_| account::is_named()).as_deref(),
    )? {
        Saved::Written(page) => {
            println!("\nPage: {}", page.display());
            page
        }
        Saved::Kept(page) => {
            println!(
                "\nThis report misses something, so the page from before was kept: {}",
                page.display()
            );
            page
        }
    };
    if open && let Err(err) = super::dashboard::open_file(&page) {
        eprintln!("warning: could not open the browser ({err:#}). Open the page yourself.");
    }
    Ok(())
}

#[cfg(test)]
mod tests;
