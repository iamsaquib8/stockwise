//! `networth`: the hand-kept ledger of money outside the portfolio
//! (`networth add|edit|remove|list|kinds`) and the report that adds it to
//! the portfolios' value: gross assets, liabilities, net worth, liquid net
//! worth and the split by asset class. The arithmetic lives in
//! [`crate::networth`]; this module loads, prices and prints.

use super::portfolio::{Valuation, load_portfolio_report_named, market_currency};
use super::*;
use crate::money;
use crate::networth::{self as nw, Item, Ledger};
use crate::portfolio as pf;
use chrono::NaiveDate;

/// `stockwise networth <action>`.
#[derive(clap::Subcommand, Debug)]
pub enum NetworthCmd {
    /// Add an item: a bank balance, deposit, retirement account, gold, property or loan
    Add {
        /// Kind: fd, rd, ppf, epf, nps, cash, bank, sgb, 401k, ira, isa, rrsp, gold-physical, real-estate, mortgage, ... (`networth kinds` lists all)
        #[arg(value_parser = nw::parse_kind)]
        kind: nw::Kind,
        /// A name you will recognise, e.g. "HDFC FD"
        name: String,
        /// The balance on --start (for an RD, the monthly instalment): 450000, 4.5L, 2cr, 50k, 1,20,000.50
        #[arg(value_parser = nw::parse_amount)]
        amount: i64,
        #[command(flatten)]
        terms: NetworthTerms,
    },
    /// Change an item: its name, amount, rate, dates or notes
    Edit {
        /// The item's number, from `networth list`
        id: u32,
        /// New name
        #[arg(long)]
        name: Option<String>,
        /// New balance; it is taken as of today unless --start says otherwise
        #[arg(long, value_parser = nw::parse_amount)]
        amount: Option<i64>,
        /// New currency code
        #[arg(long, value_name = "CODE", value_parser = crate::currency_code)]
        currency: Option<String>,
        /// New annual rate in percent, or `none` to stop interest
        #[arg(long, value_name = "PCT|none", value_parser = nw::parse_rate_setting)]
        rate: Option<nw::Setting<nw::Rate>>,
        /// New compounding
        #[arg(long, value_enum, ignore_case = true)]
        compounding: Option<nw::Compounding>,
        /// New date the amount is as of, YYYY-MM-DD
        #[arg(long, value_name = "YYYY-MM-DD", value_parser = nw::parse_start)]
        start: Option<NaiveDate>,
        /// New maturity date, YYYY-MM-DD, or `none`
        #[arg(long, value_name = "YYYY-MM-DD|none", value_parser = nw::parse_date_setting)]
        maturity: Option<nw::Setting<NaiveDate>>,
        /// New note ("" clears it)
        #[arg(long)]
        notes: Option<String>,
    },
    /// Remove an item from the ledger
    #[command(alias = "rm")]
    Remove {
        /// The item's number, from `networth list`
        id: u32,
    },
    /// Every item with its number, terms and value today
    List {
        #[command(flatten)]
        out: crate::TableOutput,
    },
    /// The kinds of item, their asset class, currency and default compounding
    Kinds {
        /// Print JSON instead of a table
        #[arg(long)]
        json: bool,
    },
}

/// The optional terms of `networth add`.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct NetworthTerms {
    /// Currency code (default: the account's country, e.g. USD for a 401k, else the market's)
    #[arg(long, value_name = "CODE", value_parser = crate::currency_code)]
    pub currency: Option<String>,
    /// Annual interest rate in percent, e.g. 7.1
    #[arg(long, value_name = "PCT", value_parser = nw::parse_rate)]
    pub rate: Option<nw::Rate>,
    /// How the rate compounds (default: the kind's, e.g. quarterly for an FD, fy for PPF and EPF)
    #[arg(long, value_enum, ignore_case = true)]
    pub compounding: Option<nw::Compounding>,
    /// Date the amount is as of, YYYY-MM-DD (default: today)
    #[arg(long, value_name = "YYYY-MM-DD", value_parser = nw::parse_start)]
    pub start: Option<NaiveDate>,
    /// Maturity date, YYYY-MM-DD (default: 15 financial years for PPF, 8 years for an SGB)
    #[arg(long, value_name = "YYYY-MM-DD", value_parser = nw::parse_date)]
    pub maturity: Option<NaiveDate>,
    /// A short note
    #[arg(long)]
    pub notes: Option<String>,
}

/// The options of the `networth` report.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct NetworthReportArgs {
    /// Currency for totals, a 3-letter code such as INR or USD (default: the market's)
    #[arg(long, value_name = "CODE", value_parser = crate::currency_code)]
    pub base: Option<String>,
    /// Accrue the ledger to this date, YYYY-MM-DD (default: today); portfolios stay at today's prices
    #[arg(long, value_name = "YYYY-MM-DD", value_parser = nw::parse_date)]
    pub as_of: Option<NaiveDate>,
    /// No network: portfolios at cost basis, items in another currency left unconverted
    #[arg(long)]
    pub offline: bool,
    /// Print JSON instead of a table
    #[arg(long)]
    pub json: bool,
}

/// `stockwise networth [ACTION]`. `one_portfolio`: `--portfolio` (or
/// `STOCKWISE_PORTFOLIO`) named the portfolio to count; otherwise all count.
pub async fn run_networth(
    action: Option<NetworthCmd>,
    report: NetworthReportArgs,
    market: Market,
    one_portfolio: bool,
) -> Result<()> {
    match action {
        None => cmd_networth(&report, market, one_portfolio).await,
        Some(NetworthCmd::Add {
            kind,
            name,
            amount,
            terms,
        }) => cmd_networth_add(kind, name, amount, terms, market),
        Some(NetworthCmd::Edit {
            id,
            name,
            amount,
            currency,
            rate,
            compounding,
            start,
            maturity,
            notes,
        }) => cmd_networth_edit(
            id,
            NetworthEdit {
                name,
                amount,
                currency,
                rate,
                compounding,
                start,
                maturity,
                notes,
            },
        ),
        Some(NetworthCmd::Remove { id }) => cmd_networth_remove(id),
        Some(NetworthCmd::List { out }) => cmd_networth_list(out.into()),
        Some(NetworthCmd::Kinds { json }) => cmd_networth_kinds(json),
    }
}

fn today() -> NaiveDate {
    chrono::Local::now().date_naive()
}

/// `1234.5` in `currency` with its symbol; negatives as `-₹1,234.50`.
fn money_text(value: f64, currency: &str) -> String {
    if value < 0.0 {
        format!("-{}", format_price(-value, Some(currency)))
    } else {
        format_price(value, Some(currency))
    }
}

fn minor_text(minor: i64, currency: &str) -> String {
    money_text(money::from_minor(minor), currency)
}

/// `text` cut to `width` columns with an ellipsis.
fn fit(text: &str, width: usize) -> String {
    let text = crate::display::clean(text);
    if text.chars().count() <= width {
        text.into_owned()
    } else {
        let mut s: String = text.chars().take(width.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}

/// "₹2,00,000.00 at 7.25% compounded quarterly from 2026-11-30, matures
/// 2027-03-31"; an item without interest is "as of" its start.
fn describe_terms(item: &Item) -> String {
    let mut s = minor_text(item.amount_minor, &item.currency);
    if item.spec().instalments {
        s.push_str(" a month");
    }
    let accrues = match (item.rate_percent, item.compounding) {
        (Some(r), Some(c)) if !r.is_zero() => {
            s.push_str(&format!(" at {r} {}", c.phrase()));
            c != nw::Compounding::Payout
        }
        _ => false,
    };
    s.push_str(&format!(
        " {} {}",
        if accrues { "from" } else { "as of" },
        item.start
    ));
    if let Some(m) = item.maturity {
        s.push_str(&format!(", matures {m}"));
    }
    s
}

fn cmd_networth_add(
    kind: nw::Kind,
    name: String,
    amount: i64,
    terms: NetworthTerms,
    market: Market,
) -> Result<()> {
    let default_maturity = terms.maturity.is_none();
    let item = Item::new(
        nw::NewItem {
            kind,
            name,
            amount_minor: amount,
            currency: terms.currency,
            rate: terms.rate,
            compounding: terms.compounding,
            start: terms.start.unwrap_or_else(today),
            maturity: terms.maturity,
            notes: terms.notes,
        },
        market_currency(market),
    )?;
    let item = Ledger::update(|l| {
        let id = l.add(item)?;
        Ok(l.get(id).cloned().expect("item just added"))
    })?;
    let spec = item.spec();
    let class = if spec.is_liability() {
        "liability".to_string()
    } else {
        spec.class.label().to_lowercase()
    };
    let what = if spec.label.eq_ignore_ascii_case(&class) {
        class
    } else {
        format!("{}, {class}", spec.label)
    };
    println!(
        "  {} Added #{} {} ({what}): {}",
        "✓".green(),
        item.id,
        crate::display::clean(&item.name).bold(),
        describe_terms(&item)
    );
    if default_maturity && let Some(m) = item.maturity {
        let rule = match spec.term {
            nw::Term::FinancialYears(y) => format!(
                "{y} financial years after the one --start falls in; for an account opened earlier, \
                 set the date on your passbook with `stockwise networth edit {} --maturity YYYY-MM-DD`",
                item.id
            ),
            nw::Term::Years(y) => format!("{y} years from --start (the issue date)"),
            nw::Term::None => String::new(),
        };
        println!("    {}", format!("Maturity {m}: {rule}.").dimmed());
    }
    if spec.accrual.is_some() && item.rate_percent.is_none() {
        println!(
            "    {}",
            format!(
                "No --rate: carried at its amount. Add one with `stockwise networth edit {} --rate PCT`.",
                item.id
            )
            .dimmed()
        );
    }
    let now = nw::value_on(&item, today())?;
    if now.value_minor != item.amount_minor {
        println!(
            "    Value today: {}",
            minor_text(now.value_minor, &item.currency).bold()
        );
    }
    Ok(())
}

/// What `networth edit` changes; `None` leaves a field as it is.
#[derive(Debug, Default)]
struct NetworthEdit {
    name: Option<String>,
    amount: Option<i64>,
    currency: Option<String>,
    rate: Option<nw::Setting<nw::Rate>>,
    compounding: Option<nw::Compounding>,
    start: Option<NaiveDate>,
    maturity: Option<nw::Setting<NaiveDate>>,
    notes: Option<String>,
}

impl NetworthEdit {
    fn is_empty(&self) -> bool {
        self.name.is_none()
            && self.amount.is_none()
            && self.currency.is_none()
            && self.rate.is_none()
            && self.compounding.is_none()
            && self.start.is_none()
            && self.maturity.is_none()
            && self.notes.is_none()
    }

    /// `item` with the changes applied, checked. A new amount without a new
    /// start is taken as of `today`, so interest already in it is not added
    /// twice. The flag says whether that happened.
    fn apply(self, item: &Item, today: NaiveDate) -> Result<(Item, bool)> {
        let mut new = item.clone();
        let mut restarted = false;
        if let Some(name) = self.name {
            new.name = name.trim().to_string();
        }
        if let Some(amount) = self.amount {
            new.amount_minor = amount;
            if self.start.is_none() && new.start != today {
                new.start = today;
                restarted = true;
            }
        }
        if let Some(c) = self.currency {
            new.currency = c.to_ascii_uppercase();
        }
        if let Some(nw::Setting(rate)) = self.rate {
            new.rate_percent = rate;
            // As on `add`: a rate takes the kind's compounding, no rate none.
            new.compounding = match rate {
                Some(_) => new.compounding.or(new.spec().accrual),
                None => None,
            };
        }
        if let Some(c) = self.compounding {
            new.compounding = Some(c);
        }
        if let Some(s) = self.start {
            new.start = s;
        }
        if let Some(nw::Setting(m)) = self.maturity {
            new.maturity = m;
        }
        if let Some(n) = self.notes {
            let n = n.trim().to_string();
            new.notes = (!n.is_empty()).then_some(n);
        }
        new.validate()?;
        Ok((new, restarted))
    }
}

fn cmd_networth_edit(id: u32, edit: NetworthEdit) -> Result<()> {
    if edit.is_empty() {
        bail!(
            "Nothing to change: pass --name, --amount, --currency, --rate, --compounding, \
             --start, --maturity or --notes"
        );
    }
    let today = today();
    let (item, restarted) = Ledger::update(|l| {
        let Some(at) = l.items.iter().position(|i| i.id == id) else {
            return Err(nw::no_such_item(l, id));
        };
        let (new, restarted) = edit.apply(&l.items[at], today)?;
        l.items[at] = new.clone();
        Ok((new, restarted))
    })?;
    println!(
        "  {} Updated #{} {}: {}",
        "✓".green(),
        item.id,
        crate::display::clean(&item.name).bold(),
        describe_terms(&item)
    );
    if restarted {
        println!(
            "    {}",
            format!(
                "The new amount is taken as of today ({today}); pass --start to date it otherwise."
            )
            .dimmed()
        );
    }
    Ok(())
}

fn cmd_networth_remove(id: u32) -> Result<()> {
    let item = Ledger::update(|l| l.remove(id).ok_or_else(|| nw::no_such_item(l, id)))?;
    println!(
        "  {} Removed #{} {} ({}): {}",
        "✓".green(),
        item.id,
        crate::display::clean(&item.name).bold(),
        item.kind.key(),
        describe_terms(&item)
    );
    Ok(())
}

fn status_text(row: &nw::ItemRow) -> String {
    let rate = row.rate_percent.map(|r| format!("{r}%"));
    let mut s = match (row.status, rate, row.compounding) {
        (nw::Status::Accruing, Some(r), Some(c)) => format!("accruing {r} {}", c.name()),
        (nw::Status::PaysOut, Some(r), _) => format!("pays out {r}"),
        (status, _, _) => status.label().to_string(),
    };
    if let Some(m) = row.maturity {
        if row.status == nw::Status::Matured {
            s.push_str(&format!(" {m}"));
        } else {
            s.push_str(&format!(", matures {m}"));
        }
    }
    s
}

fn colored_status(row: &nw::ItemRow) -> colored::ColoredString {
    let text = status_text(row);
    match row.status {
        nw::Status::Accruing => text.green(),
        nw::Status::Matured => text.yellow(),
        _ => text.dimmed(),
    }
}

fn cmd_networth_list(fmt: Format) -> Result<()> {
    let ledger = Ledger::load()?;
    let today = today();
    let rows: Vec<nw::ItemRow> = ledger
        .items
        .iter()
        .map(|i| nw::item_row(i, today).map(|(row, _)| row))
        .collect::<Result<_>>()?;
    match fmt {
        Format::Json => return output::print_json(&rows),
        Format::Csv => return output::print_csv(&rows),
        Format::Table => {}
    }
    if rows.is_empty() {
        print_empty_hint();
        return Ok(());
    }
    print_header("Net-worth ledger");
    print_item_table(&rows, None);
    println!();
    Ok(())
}

fn print_empty_hint() {
    println!(
        "\n  No net-worth items yet. Add one:\n    {}\n    {}\n",
        "stockwise networth add fd \"HDFC FD\" 2L --rate 7.25 --maturity 2027-03-31".cyan(),
        "stockwise networth add ppf \"PPF SBI\" 450000 --rate 7.1".cyan()
    );
}

/// The items, each in its own currency, and in `base` when given.
fn print_item_table(rows: &[nw::ItemRow], base: Option<&str>) {
    let name_w = rows
        .iter()
        .map(|r| crate::display::display_width(&r.name))
        .max()
        .unwrap_or(4)
        .clamp(4, 24);
    let kind_w = rows.iter().map(|r| r.kind.len()).max().unwrap_or(4).max(4);
    let mut header = format!(
        "  {} {} {} {}",
        pad_start("#", 3).bold(),
        pad_end("Name", name_w).bold(),
        pad_end("Kind", kind_w).bold(),
        pad_start("Value", 17).bold(),
    );
    if let Some(base) = base {
        header.push_str(&format!(" {}", pad_start(&format!("In {base}"), 17).bold()));
    }
    println!("{header}  {}", "Status".bold());
    for r in rows {
        let value = money_text(r.value, &r.currency);
        let value = if r.liability {
            format!("-{value}")
        } else {
            value
        };
        let mut line = format!(
            "  {} {} {} {}",
            pad_start(&r.id.to_string(), 3),
            pad_end(&fit(&r.name, name_w), name_w).cyan(),
            pad_end(r.kind, kind_w),
            pad_start(&value, 17),
        );
        if let Some(base) = base {
            let in_base = match r.value_base {
                Some(v) if r.liability => format!("-{}", money_text(v, base)),
                Some(v) => money_text(v, base),
                None => "no rate".into(),
            };
            line.push_str(&format!(" {}", pad_start(&in_base, 17)));
        }
        println!("{line}  {}", colored_status(r));
    }
}

fn cmd_networth_kinds(json: bool) -> Result<()> {
    #[derive(Serialize)]
    struct KindRow {
        kind: &'static str,
        label: &'static str,
        class: nw::AssetClass,
        liquid: bool,
        currency: Option<&'static str>,
        compounding: Option<nw::Compounding>,
        rate_percent: Option<f64>,
        aliases: &'static [&'static str],
    }
    let rows: Vec<KindRow> = nw::KINDS
        .iter()
        .map(|k| KindRow {
            kind: k.key,
            label: k.label,
            class: k.class,
            liquid: k.liquid,
            currency: k.currency,
            compounding: k.accrual,
            rate_percent: k.rate.map(nw::Rate::percent),
            aliases: k.aliases,
        })
        .collect();
    if json {
        return output::print_json(&rows);
    }
    print_header("Net-worth kinds");
    for class in nw::AssetClass::ASSETS
        .iter()
        .copied()
        .chain([nw::AssetClass::Liability])
    {
        let in_class: Vec<&KindRow> = rows.iter().filter(|r| r.class == class).collect();
        if in_class.is_empty() {
            continue;
        }
        println!("\n  {}", class.label().bold().yellow());
        for r in in_class {
            let accrual = match (r.compounding, r.rate_percent) {
                (Some(c), Some(p)) => format!("{} {p}%", c.name()),
                (Some(c), None) => c.name().to_string(),
                (None, _) => "carried at amount".to_string(),
            };
            let mut extra = Vec::new();
            if r.liquid {
                extra.push("liquid".to_string());
            }
            if let Some(c) = r.currency {
                extra.push(c.to_string());
            }
            if !r.aliases.is_empty() {
                extra.push(format!("also: {}", r.aliases.join(", ")));
            }
            println!(
                "    {} {} {} {}",
                pad_end(r.kind, 18).cyan(),
                pad_end(r.label, 34),
                pad_end(&accrual, 18).dimmed(),
                extra.join(" · ").dimmed()
            );
        }
    }
    println!(
        "\n  {}\n",
        "Liabilities and real assets are carried at the amount you enter; update them with `networth edit`."
            .dimmed()
    );
    Ok(())
}

/// The portfolios the report counts: the one `--portfolio` names, else the
/// default and every named one.
fn portfolio_names(one: bool) -> Result<Vec<Option<String>>> {
    if one {
        let name = pf::active().map(str::to_string);
        if let Some(n) = &name
            && !pf::list_names()?.contains(n)
        {
            bail!("No portfolio named '{n}'; `stockwise portfolio list` shows yours");
        }
        return Ok(vec![name]);
    }
    let mut names = vec![None];
    names.extend(pf::list_names()?.into_iter().map(Some));
    Ok(names)
}

/// A portfolio at cost basis in `base`, for when prices cannot be fetched.
/// Holdings whose currency is unknown or has no rate are left out.
fn cost_value(
    name: String,
    p: &Portfolio,
    base: &str,
    rate: &impl Fn(&str) -> Option<f64>,
) -> nw::PortfolioValue {
    let mut total: i64 = 0;
    let mut left_out = Vec::new();
    for h in &p.holdings {
        let converted = pf::symbol_currency(&h.symbol).and_then(|c| {
            let (cost, major) = market::to_major(h.cost_basis(), c);
            let r = if major.eq_ignore_ascii_case(base) {
                1.0
            } else {
                rate(&major)?
            };
            Some(money::times(money::to_minor(cost), r))
        });
        match converted {
            Some(v) => total = total.saturating_add(v),
            None => left_out.push(h.symbol.clone()),
        }
    }
    nw::PortfolioValue {
        name,
        basis: nw::Basis::Cost,
        value_minor: total,
        holdings: p.holdings.len(),
        left_out,
    }
}

async fn cmd_networth(args: &NetworthReportArgs, market: Market, one: bool) -> Result<()> {
    let src = views::LiveSource::new();
    let report = networth_report(
        &src,
        market,
        args.base.as_deref(),
        args.as_of,
        args.offline,
        one,
    )
    .await?;
    if args.json {
        return output::print_json(&report);
    }
    if report.items.is_empty() && report.portfolios.is_empty() {
        print_empty_hint();
        return Ok(());
    }
    print_report(&report);
    Ok(())
}

/// The `networth` report (also the `networth_summary` tool): the ledger
/// accrued to `as_of` (default today) plus the portfolios (`one`: only the
/// active one) in `base` (default the market's currency). `offline` uses
/// no network: portfolios at cost, no exchange rates.
pub(crate) async fn networth_report(
    src: &impl views::DataSource,
    market: Market,
    base: Option<&str>,
    as_of: Option<NaiveDate>,
    offline: bool,
    one: bool,
) -> Result<nw::Report> {
    let today = today();
    let as_of = as_of.unwrap_or(today);
    let base = base.unwrap_or(market_currency(market)).to_ascii_uppercase();
    let ledger = Ledger::load().map_err(|e| e.context(views::LocalData))?;

    // Portfolios at live prices, as `portfolio` values them; the ones that
    // cannot be priced wait for exchange rates and are taken at cost.
    let mut valued: Vec<(usize, nw::PortfolioValue)> = Vec::new();
    let mut at_cost: Vec<(usize, String, Portfolio)> = Vec::new();
    for (i, name) in portfolio_names(one)?.into_iter().enumerate() {
        let label = name.clone().unwrap_or_else(|| "default".into());
        let portfolio =
            Portfolio::load_named(name.as_deref()).map_err(|e| e.context(views::LocalData))?;
        if portfolio.holdings.is_empty() {
            if one {
                valued.push((
                    i,
                    nw::PortfolioValue {
                        name: label,
                        basis: nw::Basis::Live,
                        value_minor: 0,
                        holdings: 0,
                        left_out: Vec::new(),
                    },
                ));
            }
            continue;
        }
        if !offline
            && let Ok(r) = load_portfolio_report_named(src, market, Some(&base), Some(&label)).await
        {
            let mut left_out = r.unpriced;
            left_out.extend(r.unconverted);
            valued.push((
                i,
                nw::PortfolioValue {
                    name: label,
                    basis: nw::Basis::Live,
                    value_minor: money::to_minor(r.totals.value),
                    holdings: r.holdings.len(),
                    left_out,
                },
            ));
            continue;
        }
        at_cost.push((i, label, portfolio));
    }

    // Exchange rates into the base for the ledger and the portfolios at cost.
    let mut currencies: Vec<String> = ledger.items.iter().map(|i| i.currency.clone()).collect();
    for (_, _, p) in &at_cost {
        currencies.extend(
            p.holdings
                .iter()
                .filter_map(|h| pf::symbol_currency(&h.symbol))
                .map(|c| market::to_major(1.0, c).1),
        );
    }
    currencies.retain(|c| !c.eq_ignore_ascii_case(&base));
    currencies.sort();
    currencies.dedup();
    let mut val = Valuation::new(Vec::new(), &[], market, Some(&base));
    if !offline && !currencies.is_empty() {
        val.add_rates(src, &currencies).await;
    }
    let rate = |c: &str| val.fx.rate(&c.to_ascii_uppercase());
    for (i, name, p) in at_cost {
        valued.push((i, cost_value(name, &p, &base, &rate)));
    }
    valued.sort_by_key(|(i, _)| *i);
    let portfolios = valued.into_iter().map(|(_, p)| p).collect();

    Ok(nw::report(
        &ledger.items,
        portfolios,
        as_of,
        today,
        &base,
        rate,
    ))
}

fn print_report(r: &nw::Report) {
    let base = r.base_currency.as_str();
    print_header(&format!("Net worth · {base} · as of {}", r.as_of));
    println!(
        "  {} {} {}",
        pad_end("Asset class", 30).bold(),
        pad_start("Value", 20).bold(),
        pad_start("Share", 8).bold()
    );
    for c in &r.by_class {
        println!(
            "  {} {} {}",
            pad_end(c.label, 30),
            pad_start(&money_text(c.value, base), 20),
            pad_start(&format!("{:.1}%", c.allocation_percent), 8).dimmed()
        );
    }
    println!("  {}", "─".repeat(60).dimmed());
    let line = |label: &str, value: f64| {
        println!(
            "  {} {}",
            pad_end(label, 30),
            pad_start(&money_text(value, base), 20)
        );
    };
    line("Gross assets", r.gross_assets);
    line(
        "Liabilities",
        if r.liabilities > 0.0 {
            -r.liabilities
        } else {
            0.0
        },
    );
    let net = pad_start(&money_text(r.net_worth, base), 20);
    println!(
        "  {} {}",
        pad_end("Net worth", 30).bold(),
        if r.net_worth < 0.0 {
            net.red().bold()
        } else {
            net.green().bold()
        }
    );
    line("Liquid net worth", r.liquid_net_worth);

    if !r.portfolios.is_empty() {
        print_section("Portfolios");
        let w = r
            .portfolios
            .iter()
            .map(|p| p.name.len())
            .max()
            .unwrap_or(7)
            .max(7);
        for p in &r.portfolios {
            let basis = match p.basis {
                nw::Basis::Live => "live prices".normal(),
                nw::Basis::Cost => "cost basis (prices unavailable)".yellow(),
            };
            println!(
                "  {} {} {} {}",
                pad_end(&p.name, w).cyan(),
                pad_start(&money_text(p.value, base), 20),
                basis,
                format!("· {}", holdings_text(p.holdings)).dimmed()
            );
        }
    }

    if !r.items.is_empty() {
        print_section("Ledger");
        print_item_table(&r.items, Some(base));
    }

    if !r.unconverted.is_empty() {
        print_section(&format!("Not in the totals (no rate into {base})"));
        for u in &r.unconverted {
            println!(
                "  #{} {} {}{}",
                u.id,
                crate::display::clean(&u.name),
                if u.liability { "-" } else { "" },
                money_text(u.value, &u.currency)
            );
        }
    }

    println!();
    for n in &r.notes {
        println!("  {}", format!("• {n}").dimmed());
    }
    println!("  {}\n", nw::LIQUID_NOTE.dimmed());
}

fn holdings_text(n: usize) -> String {
    if n == 1 {
        "1 holding".into()
    } else {
        format!("{n} holdings")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    fn fd() -> Item {
        let mut item = Item::new(
            nw::NewItem {
                kind: nw::Kind::find("fd").unwrap(),
                name: "HDFC FD".into(),
                amount_minor: 20_000_000,
                currency: None,
                rate: None,
                compounding: None,
                start: d("2025-01-01"),
                maturity: None,
                notes: Some("joint".into()),
            },
            "INR",
        )
        .unwrap();
        item.id = 7;
        item
    }

    #[test]
    fn a_new_amount_is_taken_as_of_today_unless_dated() {
        let item = fd();
        let today = d("2026-11-30");
        let (new, restarted) = NetworthEdit {
            amount: Some(30_000_000),
            ..Default::default()
        }
        .apply(&item, today)
        .unwrap();
        assert!(restarted);
        assert_eq!((new.amount_minor, new.start), (30_000_000, today));
        let (new, restarted) = NetworthEdit {
            amount: Some(30_000_000),
            start: Some(d("2026-04-01")),
            ..Default::default()
        }
        .apply(&item, today)
        .unwrap();
        assert!(!restarted);
        assert_eq!(new.start, d("2026-04-01"));
    }

    #[test]
    fn edit_sets_and_clears_rate_maturity_and_notes() {
        let item = fd();
        let today = d("2026-11-30");
        let (new, _) = NetworthEdit {
            rate: Some(nw::Setting(Some(nw::Rate(72_500)))),
            maturity: Some(nw::Setting(Some(d("2027-03-31")))),
            notes: Some(" ".into()),
            ..Default::default()
        }
        .apply(&item, today)
        .unwrap();
        assert_eq!(new.rate_percent, Some(nw::Rate(72_500)));
        // A rate set later takes the kind's compounding.
        assert_eq!(new.compounding, Some(nw::Compounding::Quarterly));
        assert_eq!(new.maturity, Some(d("2027-03-31")));
        assert_eq!(new.notes, None);
        let (cleared, _) = NetworthEdit {
            rate: Some(nw::Setting(None)),
            maturity: Some(nw::Setting(None)),
            ..Default::default()
        }
        .apply(&new, today)
        .unwrap();
        assert_eq!(
            (cleared.rate_percent, cleared.compounding, cleared.maturity),
            (None, None, None)
        );
        // A maturity before the start is refused.
        assert!(
            NetworthEdit {
                maturity: Some(nw::Setting(Some(d("2024-01-01")))),
                ..Default::default()
            }
            .apply(&item, today)
            .is_err()
        );
        assert!(NetworthEdit::default().is_empty());
    }

    #[test]
    fn portfolios_at_cost_convert_or_leave_holdings_out() {
        let mut p = Portfolio::default();
        p.add("TCS.NS", 10.0, 3000.0);
        p.add("AAPL", 2.0, 150.0);
        p.add("VOD.L", 100.0, 70.0);
        let rate = |c: &str| (c == "USD").then_some(80.0);
        let v = cost_value("default".into(), &p, "INR", &rate);
        assert_eq!(v.basis, nw::Basis::Cost);
        // ₹30,000 + $300 × 80; the London holding (pence → GBP) has no rate.
        assert_eq!(v.value_minor, 3_000_000 + 2_400_000);
        assert_eq!(v.left_out, ["VOD.L"]);
        assert_eq!(v.holdings, 3);
    }

    #[test]
    fn status_text_reads_as_words() {
        let item = fd();
        let (row, _) = nw::item_row(&item, d("2026-11-30")).unwrap();
        assert_eq!(status_text(&row), "fixed");
        let mut accruing = item.clone();
        accruing.rate_percent = Some(nw::Rate(72_500));
        accruing.compounding = Some(nw::Compounding::Quarterly);
        accruing.maturity = Some(d("2027-03-31"));
        let (row, _) = nw::item_row(&accruing, d("2026-11-30")).unwrap();
        assert_eq!(
            status_text(&row),
            "accruing 7.25% quarterly, matures 2027-03-31"
        );
        let (row, _) = nw::item_row(&accruing, d("2027-06-30")).unwrap();
        assert_eq!(status_text(&row), "matured 2027-03-31");
        assert_eq!(
            describe_terms(&accruing),
            "₹2,00,000.00 at 7.25% compounded quarterly from 2025-01-01, matures 2027-03-31"
        );
        assert_eq!(describe_terms(&item), "₹2,00,000.00 as of 2025-01-01");
    }
}
