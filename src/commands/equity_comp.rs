//! `equity-comp`: RSU, ESPP and employer stock. `equity-comp import` reads a
//! stock-plan export into `equity_comp.json` and turns the shares deposited
//! into portfolio lots; `equity-comp` reports grants, vests to come, the
//! basis of every sale (with the ESPP disposition) and how much of the
//! portfolio is the employer. The rules live in [`crate::equity_comp`]; this
//! module reads files, prices and prints.

use super::portfolio::{load_portfolio_report, market_currency};
use super::*;
use crate::equity_comp::parse::{self, Dec, Event, Format, Plan};
use crate::equity_comp::{self as ec, Ledger, Residence};
use chrono::NaiveDate;

/// `--format` of `equity-comp import`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum EquityFormat {
    /// StockWise's documented CSV (`docs/guide-equity-comp.md`)
    Generic,
    /// E*TRADE / Morgan Stanley at Work: Benefit History or Gains & Losses (best effort)
    #[value(alias = "morgan-stanley-at-work")]
    Etrade,
    /// Schwab Equity Award Center transactions CSV (best effort)
    Schwab,
    /// Fidelity NetBenefits stock plan transactions (best effort)
    #[value(alias = "netbenefits")]
    Fidelity,
    /// Shareworks releases, ESPP purchase and sales reports (best effort)
    Shareworks,
}

impl From<EquityFormat> for Format {
    fn from(f: EquityFormat) -> Self {
        match f {
            EquityFormat::Generic => Format::Generic,
            EquityFormat::Etrade => Format::Etrade,
            EquityFormat::Schwab => Format::Schwab,
            EquityFormat::Fidelity => Format::Fidelity,
            EquityFormat::Shareworks => Format::Shareworks,
        }
    }
}

/// `--residence`: whose tax rules apply to the shares.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum EquityResidence {
    /// United States: W-2 income at vest, Sec. 423 ESPP dispositions
    #[value(alias = "usa")]
    Us,
    /// India: perquisite at vest or purchase, 24 months for long-term
    #[value(alias = "india")]
    In,
}

/// `stockwise equity-comp <action>`.
#[derive(clap::Subcommand, Debug)]
pub enum EquityCompCmd {
    /// Import a stock-plan export: RSU vests, ESPP purchases, sales and vests to come
    Import(EquityImportArgs),
    /// Set your employer's ticker and the concentration thresholds
    Employer {
        /// The employer's ticker, e.g. GOOGL
        symbol: String,
        /// Note employer stock above this share of the portfolio or net worth (default 10)
        #[arg(long, value_name = "PCT")]
        warn_pct: Option<f64>,
        /// Flag it as high above this share (default 20)
        #[arg(long, value_name = "PCT")]
        high_pct: Option<f64>,
    },
    /// Grants entered by hand and their vesting schedule
    #[command(subcommand)]
    Grant(GrantCmd),
}

/// `equity-comp import` (also `import equity-comp`).
#[derive(clap::Args, Debug, Clone)]
pub struct EquityImportArgs {
    /// The export: .csv, or an .xlsx workbook (every tab is read)
    pub file: String,
    /// Where the file comes from
    #[arg(long, value_enum, ignore_case = true)]
    pub format: EquityFormat,
    /// The account the shares are in (default: the format's name, e.g. etrade)
    #[arg(long, value_name = "NAME")]
    pub account: Option<String>,
    /// Ticker for files without a symbol column (Shareworks reports)
    #[arg(long, value_name = "TICKER")]
    pub symbol: Option<String>,
    /// For an .xlsx workbook: read only this tab
    #[arg(long, value_name = "NAME")]
    pub sheet: Option<String>,
    /// ESPP discount in percent for purchases whose file does not give it (e.g. 15)
    #[arg(long, value_name = "PCT", value_parser = parse_pct)]
    pub espp_discount: Option<Dec>,
    /// Rebuild these shares' lots even where the same account has lots from elsewhere
    #[arg(long)]
    pub replace: bool,
    /// Record the events only; leave the portfolio's lots alone
    #[arg(long)]
    pub no_lots: bool,
    /// Tax residence for the lots' rupee cost (default: `[profile] residence`)
    #[arg(long, value_enum, ignore_case = true)]
    pub residence: Option<EquityResidence>,
}

impl EquityImportArgs {
    /// `import equity-comp FILE --format F` with the common options.
    pub fn basic(
        file: String,
        format: EquityFormat,
        account: Option<String>,
        sheet: Option<String>,
        replace: bool,
    ) -> Self {
        Self {
            file,
            format,
            account,
            symbol: None,
            sheet,
            espp_discount: None,
            replace,
            no_lots: false,
            residence: None,
        }
    }
}

/// `stockwise equity-comp grant <action>`.
#[derive(clap::Subcommand, Debug)]
pub enum GrantCmd {
    /// Add an RSU grant: equal parts vest every --every months over --months from --start
    Add {
        /// The employer's ticker
        symbol: String,
        /// Shares granted in total
        #[arg(value_parser = parse_shares)]
        shares: Dec,
        /// Vesting start date, YYYY-MM-DD (the first vest is --every months later, or at the cliff)
        #[arg(long, value_name = "YYYY-MM-DD", value_parser = parse_day)]
        start: NaiveDate,
        /// Months the grant vests over
        #[arg(long, default_value_t = 48)]
        months: u32,
        /// Months between vests
        #[arg(long, default_value_t = 3)]
        every: u32,
        /// Months before the first vest (the parts up to it vest together)
        #[arg(long, default_value_t = 0)]
        cliff: u32,
        /// A name for the grant (default G1, G2, ...)
        #[arg(long)]
        id: Option<String>,
    },
    /// Remove a grant you added and its vests still to come
    #[command(alias = "rm")]
    Remove {
        /// The grant's name, from `equity-comp grant list`
        id: String,
    },
    /// Grants with their vested and unvested shares
    List {
        /// Print JSON instead of a table
        #[arg(long)]
        json: bool,
    },
}

/// The options of the `equity-comp` report.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct EquityReportArgs {
    /// Tax residence whose rules apply (default: `[profile] residence`, else the market's)
    #[arg(long, value_enum, ignore_case = true)]
    pub residence: Option<EquityResidence>,
    /// Currency for the concentration figures, a 3-letter code (default: the market's)
    #[arg(long, value_name = "CODE", value_parser = crate::currency_code)]
    pub base: Option<String>,
    /// No network: stored prices only, no reference exchange rates
    #[arg(long)]
    pub offline: bool,
    /// Note employer stock above this share of the portfolio or net worth (default: the saved one, else 10)
    #[arg(long, value_name = "PCT")]
    pub warn_pct: Option<f64>,
    /// Flag it as high above this share (default: the saved one, else 20)
    #[arg(long, value_name = "PCT")]
    pub high_pct: Option<f64>,
    /// Print JSON instead of tables
    #[arg(long)]
    pub json: bool,
}

fn parse_shares(s: &str) -> std::result::Result<Dec, String> {
    Dec::parse(s)
        .filter(|d| d.is_positive())
        .ok_or_else(|| format!("`{s}` is not a number of shares above zero"))
}

fn parse_pct(s: &str) -> std::result::Result<Dec, String> {
    Dec::parse(s)
        .filter(|d| d.0 >= 0 && *d < Dec::units(100))
        .ok_or_else(|| format!("`{s}` is not a percentage from 0 to 100"))
}

fn parse_day(s: &str) -> std::result::Result<NaiveDate, String> {
    NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d")
        .map_err(|_| format!("`{s}` is not a date: use YYYY-MM-DD"))
}

fn today() -> NaiveDate {
    chrono::Local::now().date_naive()
}

/// The residence whose rules apply: the flag, else `[profile] residence`,
/// else the market's.
fn residence(flag: Option<EquityResidence>, market: Market) -> Residence {
    match flag {
        Some(EquityResidence::Us) => Residence::Us,
        Some(EquityResidence::In) => Residence::India,
        None => Residence::of(super::portfolio_analyze::residence(market)),
    }
}

/// Reference rupee rates (ECB, via the FX history) for the days the ledger
/// needs them; empty when `offline` or not an Indian resident.
async fn reference_rates(
    ledger: &Ledger,
    residence: Residence,
    offline: bool,
) -> crate::fx_history::FxHistory {
    if residence != Residence::India || offline {
        return crate::fx_history::FxHistory::new("INR");
    }
    let mut needs: Vec<(String, NaiveDate)> = Vec::new();
    for e in &ledger.entries {
        let (cur, day) = match &e.event {
            Event::Vest(v) => (&v.currency, v.date),
            Event::Purchase(p) => (&p.currency, p.date),
            Event::Sale(s) => (&s.currency, s.acquired.unwrap_or(s.date).min(s.date)),
            _ => continue,
        };
        needs.push((cur.clone(), day));
    }
    crate::fx_history::FxHistory::load("INR", &needs).await
}

fn rate_fn(hist: &crate::fx_history::FxHistory) -> impl Fn(&str, NaiveDate) -> Option<Dec> + '_ {
    |cur, day| hist.rate_on(cur, day).and_then(ec::rate_dec)
}

/// `stockwise equity-comp [ACTION]`.
pub async fn run_equity_comp(
    action: Option<EquityCompCmd>,
    report: EquityReportArgs,
    market: Market,
) -> Result<()> {
    match action {
        None => cmd_equity_report(&report, market).await,
        Some(EquityCompCmd::Import(args)) => cmd_equity_import(args, market).await,
        Some(EquityCompCmd::Employer {
            symbol,
            warn_pct,
            high_pct,
        }) => cmd_equity_employer(&symbol, warn_pct, high_pct),
        Some(EquityCompCmd::Grant(GrantCmd::Add {
            symbol,
            shares,
            start,
            months,
            every,
            cliff,
            id,
        })) => cmd_grant_add(&symbol, shares, start, months, every, cliff, id),
        Some(EquityCompCmd::Grant(GrantCmd::Remove { id })) => cmd_grant_remove(&id),
        Some(EquityCompCmd::Grant(GrantCmd::List { json })) => cmd_grant_list(json, market),
    }
}

// ── import ──

/// The tables of an export: each tab of an .xlsx workbook, or the CSV.
fn read_tables(file: &str, sheet: Option<&str>) -> Result<Vec<parse::Table>> {
    let path = std::path::Path::new(file);
    if !path.exists() {
        bail!("File not found: {file}");
    }
    let bytes = std::fs::read(path).with_context(|| format!("Failed to read {file}"))?;
    if bytes.starts_with(b"PK\x03\x04") {
        let sheets = crate::xlsx::read_workbook(&bytes)
            .with_context(|| format!("Failed to read Excel (.xlsx) workbook {file}"))?;
        let picked: Vec<parse::Table> = sheets
            .into_iter()
            .filter(|s| sheet.is_none_or(|n| s.name.eq_ignore_ascii_case(n.trim())))
            .map(|s| parse::Table {
                name: s.name,
                rows: s.rows,
            })
            .collect();
        if picked.is_empty() {
            bail!("{file} has no tab named {:?}", sheet.unwrap_or_default());
        }
        return Ok(picked);
    }
    if sheet.is_some() {
        bail!("--sheet only applies to .xlsx workbooks, and {file} is not one");
    }
    let text = String::from_utf8(bytes)
        .with_context(|| format!("{file} is not valid UTF-8 text or an .xlsx workbook"))?;
    Ok(vec![parse::csv_table("", &text)])
}

/// Give purchases and ESPP sales without a discount the one from the
/// command line.
fn apply_discount(events: &mut [Event], pct: Dec) -> usize {
    let mut n = 0;
    for e in events {
        let slot = match e {
            Event::Purchase(p) if p.grant_price.is_none() => &mut p.discount_pct,
            Event::Sale(s) if s.plan == Some(Plan::Espp) && s.grant_price.is_none() => {
                &mut s.discount_pct
            }
            _ => continue,
        };
        if slot.is_none() {
            *slot = Some(pct);
            n += 1;
        }
    }
    n
}

/// How many events of each kind, for the summary line.
fn counts(events: &[Event]) -> String {
    let mut c = [0usize; 5];
    for e in events {
        let i = match e {
            Event::Grant(_) => 0,
            Event::Vest(_) => 1,
            Event::Purchase(_) => 2,
            Event::Sale(_) => 3,
            Event::Scheduled(_) => 4,
        };
        c[i] += 1;
    }
    let names = [
        ("grant", "grants"),
        ("vest", "vests"),
        ("ESPP purchase", "ESPP purchases"),
        ("sale", "sales"),
        ("vest to come", "vests to come"),
    ];
    let parts: Vec<String> = c
        .iter()
        .zip(names)
        .filter(|(n, _)| **n > 0)
        .map(|(n, (one, many))| format!("{n} {}", if *n == 1 { one } else { many }))
        .collect();
    if parts.is_empty() {
        "nothing".into()
    } else {
        parts.join(", ")
    }
}

pub async fn cmd_equity_import(args: EquityImportArgs, market: Market) -> Result<()> {
    let format: Format = args.format.into();
    let tables = read_tables(&args.file, args.sheet.as_deref())?;
    let account =
        super::account_name(args.account.as_deref())?.unwrap_or_else(|| format.name().to_string());
    let opts = parse::Options {
        today: today(),
        symbol: args.symbol.clone(),
    };
    let mut parsed = parse::parse(format, &tables, &opts)?;
    if let Some(pct) = args.espp_discount {
        apply_discount(&mut parsed.events, pct);
    }
    println!(
        "  {} {}: {} read from {}",
        "·".dimmed(),
        format.label(),
        counts(&parsed.events),
        args.file
    );
    for r in &parsed.rejected {
        let at = if r.sheet.is_empty() {
            format!("row {}", r.line)
        } else {
            format!("{} row {}", r.sheet, r.line)
        };
        println!(
            "  {} {at} ({}) not imported: {}",
            "!".yellow(),
            r.what,
            r.why.dimmed()
        );
    }
    for n in &parsed.notes {
        println!("  {}", n.dimmed());
    }
    let events = std::mem::take(&mut parsed.events);
    let merged = Ledger::update(|l| Ok(l.merge(events, format.name(), &account)))?;
    println!(
        "  {} {} new, {} already recorded, in account `{}` ({}).",
        "✓".green(),
        merged.added,
        merged.already,
        account,
        crate::portfolio::scoped_file(ec::FILE)
    );
    if args.no_lots {
        return Ok(());
    }
    let ledger = Ledger::load()?;
    let residence = residence(args.residence, market);
    let hist = reference_rates(&ledger, residence, false).await;
    let rates = rate_fn(&hist);
    let book = ec::book(&ledger, residence, &rates);
    let out = Portfolio::update(|p| {
        Ok(ec::sync_portfolio(
            p,
            &book,
            residence,
            &rates,
            args.replace,
        ))
    })?;
    for s in &out.synced {
        println!(
            "  {} {} ({}): {} lot(s) from vests and purchases, {} sale(s); {} shares held",
            "✓".green(),
            s.symbol.cyan().bold(),
            s.account,
            s.lots,
            s.sales,
            Dec::parse(&format!("{:.6}", s.shares)).unwrap_or_default()
        );
    }
    for s in &out.skipped {
        println!("  {} {s}", "!".yellow());
    }
    println!(
        "  {}",
        "Sales to cover tax at vest are shown by `stockwise equity-comp`, not as portfolio sales: those shares never reached the account."
            .dimmed()
    );
    Ok(())
}

// ── employer, grants ──

fn cmd_equity_employer(symbol: &str, warn: Option<f64>, high: Option<f64>) -> Result<()> {
    let sym = symbol.trim().to_uppercase();
    if sym.is_empty() || sym.contains(char::is_whitespace) {
        bail!("`{symbol}` is not a ticker");
    }
    let (w, h) = Ledger::update(|l| {
        let w = warn.or(l.warn_pct).unwrap_or(ec::DEFAULT_WARN_PCT);
        let h = high.or(l.high_pct).unwrap_or(ec::DEFAULT_HIGH_PCT);
        if !(w.is_finite() && h.is_finite() && w > 0.0 && w < h && h <= 100.0) {
            bail!("Thresholds must satisfy 0 < --warn-pct < --high-pct <= 100 (got {w} and {h})");
        }
        l.employer = Some(sym.clone());
        l.warn_pct = warn.or(l.warn_pct);
        l.high_pct = high.or(l.high_pct);
        Ok((w, h))
    })?;
    println!(
        "  {} Employer stock: {}. Noted above {w}% of the portfolio or net worth, high above {h}%.",
        "✓".green(),
        sym.cyan().bold()
    );
    Ok(())
}

fn cmd_grant_add(
    symbol: &str,
    shares: Dec,
    start: NaiveDate,
    months: u32,
    every: u32,
    cliff: u32,
    id: Option<String>,
) -> Result<()> {
    let sym = symbol.trim().to_uppercase();
    if sym.is_empty() || sym.contains(char::is_whitespace) {
        bail!("`{symbol}` is not a ticker");
    }
    let vests = ec::schedule(shares, start, months, every, cliff)?;
    let today = today();
    let (id, future, past) = Ledger::update(|l| {
        let is_grant = |e: &ec::Entry, id: &str| matches!(&e.event, Event::Grant(g) if g.symbol == sym && g.grant_id.as_deref() == Some(id));
        let id = match id.clone() {
            Some(id) => id.trim().to_string(),
            None => (1..)
                .map(|n| format!("G{n}"))
                .find(|c| !l.entries.iter().any(|e| is_grant(e, c)))
                .unwrap_or_else(|| "G1".into()),
        };
        if id.is_empty() {
            bail!("--id can't be empty");
        }
        if l.entries.iter().any(|e| is_grant(e, &id)) {
            bail!(
                "{sym} already has a grant {id}: remove it first with `equity-comp grant remove {id}`"
            );
        }
        let entry = |event| ec::Entry {
            source: "manual".into(),
            account: "manual".into(),
            event,
        };
        l.entries.push(entry(Event::Grant(parse::Grant {
            symbol: sym.clone(),
            grant_id: Some(id.clone()),
            plan: Plan::Rsu,
            date: Some(start),
            shares,
        })));
        let mut future = 0;
        for (date, q) in vests.iter().filter(|(d, _)| *d > today) {
            l.entries.push(entry(Event::Scheduled(parse::Scheduled {
                symbol: sym.clone(),
                grant_id: Some(id.clone()),
                date: *date,
                shares: *q,
            })));
            future += 1;
        }
        Ok((id, future, vests.len() - future))
    })?;
    println!(
        "  {} Grant {} of {} {}: {future} vest(s) to come.",
        "✓".green(),
        id.bold(),
        shares,
        sym.cyan().bold()
    );
    if past > 0 {
        println!(
            "  {}",
            format!(
                "{past} vest date(s) are already past: import those vests from your broker (`equity-comp import`) so their value at vest is recorded."
            )
            .dimmed()
        );
    }
    Ok(())
}

fn cmd_grant_remove(id: &str) -> Result<()> {
    let removed = Ledger::update(|l| {
        let before = l.entries.len();
        l.entries.retain(|e| {
            let gid = match &e.event {
                Event::Grant(g) => g.grant_id.as_deref(),
                Event::Scheduled(s) => s.grant_id.as_deref(),
                _ => None,
            };
            !(e.source == "manual" && gid == Some(id))
        });
        Ok(before - l.entries.len())
    })?;
    if removed == 0 {
        bail!(
            "No grant {id} entered with `equity-comp grant add` (`equity-comp grant list` shows them)"
        );
    }
    println!(
        "  {} Removed grant {id} ({removed} record(s)).",
        "✓".green()
    );
    Ok(())
}

fn cmd_grant_list(json: bool, market: Market) -> Result<()> {
    let ledger = Ledger::load().map_err(|e| e.context(views::LocalData))?;
    let rep = ec::report(&ledger, residence(None, market), today(), &|_, _| None);
    if json {
        return output::print_json(&rep.grants);
    }
    if rep.grants.is_empty() {
        println!(
            "  No grants yet. Add one with `stockwise equity-comp grant add SYMBOL SHARES --start YYYY-MM-DD`, or import your broker's export."
        );
        return Ok(());
    }
    print_grants(&rep.grants);
    Ok(())
}

// ── the report ──

/// Employer stock against the active portfolio (and net worth, when the
/// net-worth ledger has items), at today's prices or stored ones.
async fn employer_concentration(
    ledger: &Ledger,
    args: &EquityReportArgs,
    market: Market,
    today: NaiveDate,
) -> Result<Option<ec::Concentration>> {
    let Some(sym) = ledger.employer_symbol() else {
        return Ok(None);
    };
    let report = if args.offline {
        load_portfolio_report(&super::checkup::OfflineSource, market, args.base.as_deref()).await?
    } else {
        load_portfolio_report(&views::LiveSource::new(), market, args.base.as_deref()).await?
    };
    let currency = report
        .totals
        .currency
        .clone()
        .or_else(|| args.base.clone())
        .unwrap_or_else(|| market_currency(market).to_string());
    let row = report
        .holdings
        .iter()
        .find(|h| h.symbol.eq_ignore_ascii_case(&sym));
    let (value, at_cost, per_share) = match row {
        Some(h) => match h.value_base {
            Some(v) => (v, false, (h.shares > 0.0).then(|| v / h.shares)),
            None => (h.cost_basis_base.unwrap_or(h.cost_basis), true, None),
        },
        None => (0.0, false, None),
    };
    let portfolio_value = report.totals.value + if at_cost { value } else { 0.0 };
    let unvested = ledger.unvested(&sym, today);
    let unvested_value = per_share
        .filter(|_| unvested.is_positive())
        .map(|p| p * unvested.as_f64());
    let net_worth = match crate::networth::Ledger::load() {
        Ok(l) if !l.items.is_empty() => {
            let r = if args.offline {
                super::networth::networth_report(
                    &super::checkup::OfflineSource,
                    market,
                    Some(&currency),
                    None,
                    true,
                    true,
                )
                .await
            } else {
                super::networth::networth_report(
                    &views::LiveSource::new(),
                    market,
                    Some(&currency),
                    None,
                    false,
                    true,
                )
                .await
            };
            r.ok().map(|r| r.net_worth).filter(|n| *n > 0.0)
        }
        _ => None,
    };
    let (warn, high) = ledger.thresholds();
    Ok(Some(ec::concentration(
        &sym,
        &currency,
        value,
        portfolio_value,
        net_worth,
        unvested_value,
        (args.warn_pct.unwrap_or(warn), args.high_pct.unwrap_or(high)),
        at_cost,
    )))
}

pub async fn cmd_equity_report(args: &EquityReportArgs, market: Market) -> Result<()> {
    if let (Some(w), Some(h)) = (args.warn_pct, args.high_pct)
        && w >= h
    {
        bail!("--warn-pct ({w}) must be below --high-pct ({h})");
    }
    let ledger = Ledger::load().map_err(|e| e.context(views::LocalData))?;
    let today = today();
    let residence = residence(args.residence, market);
    if ledger.entries.is_empty() && !args.json {
        println!("  No equity compensation recorded yet.");
        println!(
            "  Import your broker's export:  {}",
            "stockwise equity-comp import FILE --format etrade|schwab|fidelity|shareworks|generic"
                .bold()
        );
        println!(
            "  Or add a grant by hand:       {}",
            "stockwise equity-comp grant add SYMBOL SHARES --start YYYY-MM-DD".bold()
        );
        return Ok(());
    }
    let hist = reference_rates(&ledger, residence, args.offline).await;
    let rates = rate_fn(&hist);
    let mut rep = ec::report(&ledger, residence, today, &rates);
    match employer_concentration(&ledger, args, market, today).await {
        Ok(c) => rep.concentration = c,
        Err(e) => rep
            .notes
            .push(format!("Employer concentration not checked: {e:#}")),
    }
    if rep.employer.is_none() && ledger.symbols().len() > 1 {
        rep.notes.push(
            "Several tickers are recorded: name your employer's with `stockwise equity-comp employer SYMBOL` for the concentration check.".into(),
        );
    }
    if args.json {
        return output::print_json(&rep);
    }
    print_report(&rep);
    Ok(())
}

fn dec_cell(d: Dec) -> String {
    d.to_string()
}

fn money_opt(v: Option<i64>, currency: &str) -> String {
    v.map_or_else(|| "–".into(), |m| ec::money(m, currency))
}

fn print_grants(grants: &[ec::GrantRow]) {
    print_section("Grants");
    println!(
        "  {:<8} {:<12} {:<5} {:>10} {:>10} {:>10}  Next vest",
        "Symbol", "Grant", "Plan", "Granted", "Vested", "Unvested"
    );
    for g in grants {
        println!(
            "  {:<8} {:<12} {:<5} {:>10} {:>10} {:>10}  {}",
            g.symbol.cyan(),
            g.grant_id.as_deref().unwrap_or("–"),
            g.plan.label(),
            g.granted.map_or("–".into(), dec_cell),
            dec_cell(g.vested),
            dec_cell(g.unvested),
            g.next_vest.map_or("–".into(), |d| d.to_string())
        );
    }
}

fn print_report(rep: &ec::Report) {
    print_header(&format!(
        "Equity compensation — tax residence: {}",
        rep.residence.label()
    ));
    if let Some(c) = &rep.concentration {
        let mark = match c.level {
            ec::Level::High => "●".red().to_string(),
            ec::Level::Warn => "●".yellow().to_string(),
            ec::Level::Ok => "○".green().to_string(),
        };
        println!("  {mark} {}", c.sentence());
        let mut line = format!(
            "{} held: {}",
            c.symbol,
            format_price(c.value, Some(&c.currency))
        );
        if let Some(u) = c.unvested_value {
            line.push_str(&format!(
                ", unvested {}",
                format_price(u, Some(&c.currency))
            ));
        }
        if c.at_cost {
            line.push_str(" (at cost: no price)");
        }
        println!("    {}", line.dimmed());
    }
    if !rep.grants.is_empty() {
        print_grants(&rep.grants);
    }
    if !rep.upcoming.is_empty() {
        print_section("Vests to come");
        for u in rep.upcoming.iter().take(8) {
            println!(
                "  {}  {:<8} {:>10} shares  in {} days{}",
                u.date,
                u.symbol.cyan(),
                dec_cell(u.shares),
                u.days,
                u.grant_id
                    .as_deref()
                    .map_or(String::new(), |g| format!("  ({g})"))
            );
        }
        if rep.upcoming.len() > 8 {
            println!(
                "  {}",
                format!("… {} more (--json lists all)", rep.upcoming.len() - 8).dimmed()
            );
        }
    }
    if !rep.vests.is_empty() {
        print_section("RSU vests (income at vest = cost basis)");
        println!(
            "  {:<10} {:<8} {:>9} {:>9} {:>9} {:>11} {:>14}{}",
            "Date",
            "Symbol",
            "Vested",
            "Withheld",
            "Net",
            "FMV",
            "Income",
            if rep.residence == Residence::India {
                "   Perquisite ₹"
            } else {
                ""
            }
        );
        for v in &rep.vests {
            let inr = if rep.residence == Residence::India {
                format!("   {}", money_opt(v.income_inr, "INR"))
            } else {
                String::new()
            };
            println!(
                "  {:<10} {:<8} {:>9} {:>9} {:>9} {:>11} {:>14}{}",
                v.date,
                v.symbol.cyan(),
                dec_cell(v.shares),
                dec_cell(v.withheld),
                dec_cell(v.net),
                format_price(v.fmv.as_f64(), Some(&v.currency)),
                money_opt(v.income, &v.currency),
                inr
            );
        }
    }
    if !rep.purchases.is_empty() {
        print_section("ESPP purchases");
        println!(
            "  {:<10} {:<8} {:>9} {:>10} {:>10} {:>12}  Qualifies from",
            "Date", "Symbol", "Shares", "Paid", "FMV", "Discount"
        );
        for p in &rep.purchases {
            println!(
                "  {:<10} {:<8} {:>9} {:>10} {:>10} {:>12}  {}",
                p.date,
                p.symbol.cyan(),
                dec_cell(p.shares),
                format_price(p.price.as_f64(), Some(&p.currency)),
                format_price(p.fmv.as_f64(), Some(&p.currency)),
                money_opt(p.discount, &p.currency),
                p.qualifies_from.map_or("–".into(), |d| d.to_string())
            );
        }
    }
    if !rep.holdings.is_empty() {
        print_section("Shares held (basis = FMV at vest or purchase)");
        println!(
            "  {:<8} {:<5} {:<10} {:>9} {:>11} {:>13}  {:<12} ESPP qualifies",
            "Symbol", "Plan", "Acquired", "Shares", "Basis/sh", "Basis", "Long-term"
        );
        for h in &rep.holdings {
            let qualifies = match (h.qualifies_from, h.days_to_qualify) {
                (Some(d), Some(n)) => format!("{d} (in {n} days)"),
                (Some(d), None) => format!("{d} (already)"),
                _ => "–".into(),
            };
            println!(
                "  {:<8} {:<5} {:<10} {:>9} {:>11} {:>13}  {:<12} {}",
                h.symbol.cyan(),
                h.plan.label(),
                h.acquired,
                dec_cell(h.shares),
                format_price(h.basis_per_share.as_f64(), Some(&h.currency)),
                money_opt(h.basis, &h.currency),
                h.long_term_from.map_or("–".into(), |d| d.to_string()),
                qualifies
            );
        }
    }
    if !rep.realized.is_empty() {
        print_section("Sales (adjusted basis)");
        println!(
            "  {:<10} {:<8} {:<5} {:>9} {:>12} {:>12} {:>11} {:>12}  {:<5} Type",
            "Sold", "Symbol", "Plan", "Shares", "Proceeds", "Basis", "Wages", "Gain", "Term"
        );
        for r in &rep.realized {
            let kind = if r.sell_to_cover {
                "sell-to-cover".to_string()
            } else {
                r.disposition
                    .map_or(String::new(), |d| d.label().to_string())
            };
            let term = match r.long_term {
                Some(true) => "long",
                Some(false) => "short",
                None => "–",
            };
            println!(
                "  {:<10} {:<8} {:<5} {:>9} {:>12} {:>12} {:>11} {:>12}  {:<5} {}",
                r.sold,
                r.symbol.cyan(),
                r.plan.map_or("–", Plan::label),
                dec_cell(r.shares),
                ec::money(r.proceeds, &r.currency),
                money_opt(r.basis, &r.currency),
                r.ordinary_income
                    .map_or("–".into(), |m| ec::money(m, &r.currency)),
                money_opt(r.gain, &r.currency),
                term,
                kind
            );
            if let Some(i) = &r.india {
                println!(
                    "      {} cost {}  proceeds {}  gain {}  {}",
                    "₹".dimmed(),
                    money_opt(i.cost, "INR"),
                    money_opt(i.proceeds, "INR"),
                    money_opt(i.gain, "INR"),
                    if i.long_term {
                        "long-term (24 months)"
                    } else {
                        "short-term"
                    }
                );
            }
            if let Some(flag) = &r.basis_flag {
                println!("      {} {}", "!".yellow(), flag);
            }
            if let Some(note) = &r.note {
                println!("      {}", note.dimmed());
            }
        }
    }
    if !rep.notes.is_empty() {
        println!();
        for n in &rep.notes {
            println!("  {}", n.dimmed());
        }
    }
    println!("\n  {}\n", rep.disclaimer.dimmed().italic());
}

// ── portfolio checkup ──

/// The employer-stock facts `portfolio checkup` adds, from its analysis:
/// `None` without an employer ticker (or the ledger cannot be read).
pub(crate) fn checkup_facts(
    analysis: &crate::portfolio_analysis::Analysis,
) -> Option<crate::checkup::EmployerFacts> {
    let ledger = Ledger::load().ok()?;
    let sym = ledger.employer_symbol()?;
    let total = analysis.value;
    let pos = analysis
        .positions
        .iter()
        .find(|p| p.symbol.eq_ignore_ascii_case(&sym));
    let value = pos.and_then(|p| p.value_base).unwrap_or(0.0);
    let per_share = pos
        .filter(|p| p.shares > 0.0)
        .and_then(|p| Some(p.value_base? / p.shares));
    let unvested = ledger.unvested(&sym, today());
    let unvested_value = per_share
        .filter(|_| unvested.is_positive())
        .map(|p| p * unvested.as_f64());
    if value <= 0.0 && unvested_value.is_none() {
        return None;
    }
    let (warn_pct, high_pct) = ledger.thresholds();
    let c = ec::concentration(
        &sym,
        &analysis.base_currency,
        value,
        total,
        None,
        unvested_value,
        (warn_pct, high_pct),
        false,
    );
    Some(crate::checkup::EmployerFacts {
        symbol: sym,
        value,
        weight_pct: c.pct_of_portfolio,
        unvested_value,
        with_unvested_pct: c.pct_with_unvested,
        warn_pct,
        high_pct,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discount_from_the_command_line_fills_only_gaps() {
        let csv = "type,symbol,date,shares,fmv,price,offering_fmv,discount_pct\n\
                   espp,ACME,2024-06-28,10,60,51,60,\n\
                   espp,ACME,2024-12-31,10,70,59.5,70,10\n";
        let opts = parse::Options {
            today: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            symbol: None,
        };
        let mut p = parse::parse(Format::Generic, &[parse::csv_table("", csv)], &opts).unwrap();
        assert_eq!(apply_discount(&mut p.events, Dec::units(15)), 1);
        let discounts: Vec<Option<Dec>> = p
            .events
            .iter()
            .map(|e| match e {
                Event::Purchase(p) => p.discount_pct,
                _ => None,
            })
            .collect();
        assert_eq!(discounts, [Some(Dec::units(15)), Some(Dec::units(10))]);
        assert_eq!(counts(&p.events), "2 ESPP purchases");
    }

    #[test]
    fn flags_parse() {
        assert!(parse_pct("15").is_ok() && parse_pct("150").is_err());
        assert!(parse_shares("0").is_err() && parse_shares("12.5").is_ok());
        assert!(parse_day("2026-02-30").is_err());
    }
}
