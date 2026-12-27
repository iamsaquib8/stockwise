//! `stockwise order rename`: a share that has a new symbol.
//!
//! Yahoo gives the whole history under the new symbol and nothing under the old one, so prices follow by
//! themselves. What is booked does not: the paper account and imported holdings keep the old name, for
//! which there is no price any more. Nobody publishes a list of new symbols that StockWise may read, so the
//! user names both, sees what would change, and agrees.

use crate::cli::account::{self, Account};
use crate::cli::config::WorkspaceConfig;
use crate::cli::error::{CliError, bail_invalid, bail_rejected};
use crate::cli::run_days::{self, Renaming};
use crate::cli::{OutputFormat, holdings, own, paper, run_log, symbols};
use anyhow::{Context, Result};
use serde::Serialize;
use std::path::Path;
use stockwise_engine::{PaperBackplane, price_jumped};
use stockwise_types::{InstrumentId, Price};
use stockwise_vault::{SegmentKind, Vault};
use stockwise_venues::history::{DAY_NS, now_ns, session_date};
use stockwise_venues::{KeylessRouter, MarketFeed, ensure_supported};

/// A run writes at least this often that it is still on.
const STILL_ON_NS: i64 = 20 * 60 * 1_000_000_000;

/// Where everything is kept.
struct Places<'a> {
    /// Every paper account: a share has its new symbol in all of them.
    papers: &'a [Account],
    holdings: &'a Path,
    vault: &'a Path,
}

/// What is booked in one account, and the last price known there.
type InPaper = (Option<String>, Option<Price>);

/// What is there under the old symbol.
#[derive(Debug, Serialize)]
struct Found {
    old: String,
    new: String,
    /// Lines for the user, one for each place.
    booked: Vec<String>,
    /// What the user has to look at.
    notes: Vec<String>,
    renamed: bool,
}

fn name(id: &InstrumentId) -> String {
    let id = id.to_string();
    id.strip_prefix("AUTO:").unwrap_or(&id).to_string()
}

/// Refuse while a `run` is on that trades one of the `shares`, by its notes. Those of an older version, and of
/// one that could not take its locks, tell of it in no other way.
fn ensure_no_run(paper: &Path, shares: [&InstrumentId; 2]) -> Result<()> {
    let since_ns = now_ns() - STILL_ON_NS;
    let starts = run_log::read_all(&run_log::dir_beside(paper))?;
    let on = |past: &&run_log::Past| past.stopped_ns.is_none() && past.last_ns > since_ns;
    for past in starts.iter().filter(on) {
        let symbols = past.settings.symbols.iter();
        let ids: Vec<InstrumentId> = symbols.filter_map(|s| s.parse().ok()).collect();
        if let Some(share) = shares.into_iter().find(|share| ids.contains(share)) {
            return Err(still_on(&name(share)));
        }
    }
    Ok(())
}

fn still_on(share: &str) -> anyhow::Error {
    CliError::Rejected(format!(
        "a `run` with {share} is still on, or ended without a word less than 20 minutes ago. Stop it, rename the \
         share, and start it with the new symbol"
    ))
    .into()
}

/// Refuse when the feed quotes the new symbol in other money than `old` is booked in.
fn ensure_same_money(
    account: &PaperBackplane,
    old: &InstrumentId,
    quoted: &InstrumentId,
) -> Result<()> {
    let fills = account.ledger().fills.iter();
    let booked = fills.rev().find(|f| f.instrument == *old);
    let booked = booked.map_or_else(|| old.quote_currency().ok(), |f| Some(f.fee.currency));
    let now = match quoted.quote_currency() {
        Ok(now) => now,
        Err(why) => bail_rejected!("it is not known what {} is quoted in: {why}", name(quoted)),
    };
    if let Some(booked) = booked.filter(|booked| *booked != now) {
        bail_rejected!(
            "{} is booked in {}, and {} is quoted in {}, so they are not one share. Nothing was changed",
            name(old),
            booked.code(),
            name(quoted),
            now.code()
        );
    }
    let units = (account.saved_unit(old)?, quoted.unit());
    if let (Some(was), Some(now)) = units
        && was != now
    {
        bail_rejected!(
            "{} was quoted in {was}, and {} is quoted in {now}. Nothing was changed",
            name(old),
            name(quoted)
        );
    }
    Ok(())
}

/// What is booked for `old`, and the last price known of it.
///
/// An error when it cannot be the same share as `new`, which the feed names `quoted`.
fn in_paper(
    paper: &Account,
    [old, new]: [&InstrumentId; 2],
    quoted: &InstrumentId,
) -> Result<InPaper> {
    let Some(account) = PaperBackplane::look(&paper.path)? else {
        return Ok((None, None));
    };
    let fills = &account.ledger().fills;
    let fills = fills.iter().filter(|f| f.instrument == *old).count();
    let orders = account.open_orders()?;
    let orders = orders.iter().filter(|o| o.instrument == *old).count();
    if fills + orders == 0 {
        return Ok((None, None));
    }
    account.check_rename(old, new)?;
    ensure_same_money(&account, old, quoted)?;
    let held = account.ledger().position(old).map(|p| p.net_qty());
    let own = paper.name.as_ref().map(|name| format!(" {name}"));
    let text = format!(
        "paper account{}: {} held, {fills} fill(s), {orders} waiting order(s)",
        own.unwrap_or_default(),
        held.unwrap_or_default().normalize()
    );
    let check = account.split_check_of(old)?;
    let last = check.and_then(|c| c.seen.max_by_time(c.looked));
    Ok((Some(text), last))
}

/// [`in_paper`] for every account.
fn in_papers(
    papers: &[Account],
    symbols: [&InstrumentId; 2],
    quoted: &InstrumentId,
) -> Result<Vec<InPaper>> {
    let each = papers.iter().map(|paper| {
        let found = in_paper(paper, symbols, quoted);
        // The usual one alone needs no name.
        match &paper.name {
            Some(_) => found.with_context(|| paper.text()),
            None => found,
        }
    });
    each.collect()
}

trait Newer {
    /// The price of the newer of the two.
    fn max_by_time(self, other: Self) -> Option<Price>;
}

impl Newer for Option<(Price, i64)> {
    fn max_by_time(self, other: Self) -> Option<Price> {
        let both = self.into_iter().chain(other);
        both.max_by_key(|(_, ts_ns)| *ts_ns).map(|(price, _)| price)
    }
}

/// [`change`] for one account after the other. When one fails, those before it are done, and the same command does the
/// rest.
fn change_all(
    places: &Places<'_>,
    held: &[Renaming],
    symbols: [&InstrumentId; 2],
    booked: &[InPaper],
    now_ns: i64,
) -> Result<()> {
    let mut done: Vec<&str> = Vec::new();
    for ((paper, held), (own, _)) in places.papers.iter().zip(held).zip(booked) {
        let changed = change(
            &paper.path,
            places.holdings,
            held,
            symbols,
            own.is_some(),
            now_ns,
        );
        if let Err(why) = changed {
            return Err(if done.is_empty() {
                why
            } else {
                why.context(format!(
                    "the share is renamed in the paper accounts {} and not yet in {}; run the same command again",
                    done.join(", "),
                    paper.id()
                ))
            });
        }
        done.push(paper.id());
    }
    Ok(())
}

/// Change every place. A refusal of the account comes before anything is changed. When a file cannot be
/// written after that, the account stays as it was, and the same command does the rest: each step can be done
/// twice. Nothing is put back, because another program may have written the same file since.
fn change(
    paper: &Path,
    holdings: &Path,
    held: &Renaming,
    [old, new]: [&InstrumentId; 2],
    in_account: bool,
    now_ns: i64,
) -> Result<()> {
    let mut noted = None;
    // The note last: `compare` and `report` go by it, also when the rest was not done.
    let mut files = || -> Result<()> {
        held.rename([old, new])?;
        holdings::rename(holdings, old, new)?;
        noted = Some(run_log::note_rename(
            &run_log::dir_beside(paper),
            old,
            new,
            now_ns,
        )?);
        Ok(())
    };
    let again = |error: anyhow::Error| {
        error.context(format!(
            "the rename is not finished, and the paper account is as before; run the same command again to move \
             the rest to {}",
            name(new)
        ))
    };
    if !in_account {
        return files().map_err(again);
    }
    let mut failed = None;
    let renamed = PaperBackplane::open(paper)?.rename_with(old, new, || {
        files().map_err(|e| {
            let text = format!("{e:#}");
            failed = Some(e);
            text
        })
    });
    if renamed.is_err()
        && let Some(noted) = noted
    {
        // The account could not be saved in the end.
        noted.take_back()?;
    }
    match (renamed, failed) {
        (_, Some(e)) => Err(again(e)),
        (renamed, None) => Ok(renamed.map(|_| ())?),
    }
}

/// Where the settings name `id`. That file is the user's own, so it is not changed.
fn in_settings(cfg: &WorkspaceConfig, id: &InstrumentId) -> Vec<&'static str> {
    let lots = cfg.lots.iter().any(|lot| lot.symbol == *id);
    let groups = cfg.groups.iter().any(|g| g.watch.contains(id));
    let alerts = cfg.alerts.iter().any(|a| {
        let mut words = a.when.split_whitespace();
        words.any(|w| w.parse().is_ok_and(|w: InstrumentId| w == *id))
    });
    [
        (lots, "[[lots]]"),
        (groups, "the watchlist"),
        (alerts, "[[alerts]]"),
    ]
    .into_iter()
    .filter_map(|(there, what)| there.then_some(what))
    .collect()
}

/// Whether `feed` has bars of `new` from the first saved days of `old`. Then the saved ones are not needed.
async fn has_history(feed: &dyn MarketFeed, new: &InstrumentId, first_ns: i64) -> bool {
    let from = first_ns - DAY_NS;
    let bars = feed
        .fetch_history(new, "1d", from, from + 14 * DAY_NS)
        .await;
    bars.is_ok_and(|history| !history.bars.is_empty())
}

async fn rename(
    feed: &dyn MarketFeed,
    cfg: &WorkspaceConfig,
    places: &Places<'_>,
    [old, new]: [&InstrumentId; 2],
    agreed: impl FnOnce(&Found) -> Result<bool>,
) -> Result<Found> {
    if old == new {
        bail_invalid!("`{}` and `{}` are the same symbol", name(old), name(new));
    }
    ensure_supported(new)?;
    if old.is_crypto_pair() || new.is_crypto_pair() {
        bail_invalid!("only shares can be renamed");
    }
    // Before a mistyped symbol gets a holding.
    let quote = symbols::suggest(new, feed.fetch_quote(new).await).await?;
    let papers = in_papers(places.papers, [old, new], &quote.instrument)?;
    let imported = holdings::booked(places.holdings, old, new)?;
    let mut found = Found {
        old: name(old),
        new: name(new),
        booked: papers
            .iter()
            .filter_map(|(booked, _)| booked.clone())
            .chain(imported.iter().cloned())
            .collect(),
        notes: Vec::new(),
        renamed: false,
    };
    if found.booked.is_empty() {
        let is_saved =
            places.vault.exists() && first_saved(&Vault::open(places.vault)?, old)?.is_some();
        let mut was_renamed = false;
        for paper in places.papers {
            was_renamed |= run_log::was_renamed(&run_log::dir_beside(&paper.path), old, new)?;
        }
        if !is_saved || !was_renamed {
            bail_invalid!(
                "nothing in the paper account or your imported holdings is under {}",
                found.old
            );
        }
        // The rename is done, and the saved prices could not be moved then.
        found
            .booked
            .push("saved prices: still under the old symbol".into());
        if agreed(&found)? {
            found
                .notes
                .extend(set_aside(feed, places.vault, [old, new]).await?);
            found.renamed = true;
        }
        return Ok(found);
    }
    for paper in places.papers {
        ensure_no_run(&paper.path, [old, new])?;
        let days = run_days::dir_beside(&paper.path);
        if let Err(share) = Renaming::hold(&days, [old, new], false)? {
            return Err(still_on(&share));
        }
    }
    if feed.fetch_quote(old).await.is_ok() {
        found.notes.push(format!(
            "the price feed still has a price of {0}. If {0} is another company now and you traded it since, \
             those trades move too, so do not rename it then",
            found.old
        ));
    }
    let mut last = papers.iter().filter_map(|(_, last)| *last);
    if let Some(last) = last.find(|last| price_jumped(*last, quote.last)) {
        found.notes.push(format!(
            "the last price known of {} is {last}, and {} is at {} now. After a split that is right; \
             without one they may be two companies",
            found.old, found.new, quote.last
        ));
    }
    let settings = in_settings(cfg, old);
    if !settings.is_empty() {
        found.notes.push(format!(
            "{} is also in your settings file, under {}; change it there yourself",
            found.old,
            settings.join(" and ")
        ));
    }
    // Looking for them makes their folder.
    let has_own = places.vault.join("own").exists();
    for kind in [SegmentKind::Bars1d, SegmentKind::Bars1m] {
        if has_own && own::has(places.vault, old, kind) {
            found.notes.push(format!(
                "your own prices of {} stay under that name; to test {} on them, load the file again for it",
                found.old, found.new
            ));
            break;
        }
    }
    if !agreed(&found)? {
        return Ok(found);
    }
    // Kept until all is renamed, so that no `run` begins in between.
    let mut held = Vec::new();
    for paper in places.papers {
        match Renaming::hold(&run_days::dir_beside(&paper.path), [old, new], true)? {
            Ok(own) => held.push(own),
            Err(share) => return Err(still_on(&share)),
        }
    }
    // The answer can take a while, and it was about what was shown.
    for paper in places.papers {
        ensure_no_run(&paper.path, [old, new])?;
    }
    let texts = |papers: &[InPaper]| -> Vec<Option<String>> {
        papers.iter().map(|(booked, _)| booked.clone()).collect()
    };
    let now = in_papers(places.papers, [old, new], &quote.instrument)?;
    if texts(&now) != texts(&papers) || holdings::booked(places.holdings, old, new)? != imported {
        bail_rejected!(
            "what is booked under {} changed while this waited, so nothing was renamed; run the command again",
            found.old
        );
    }
    // The time of now: a `run` can have started and ended while the question waited.
    change_all(places, &held, [old, new], &papers, now_ns())?;
    found.renamed = true;
    // From here on the rename is done, whatever happens to the saved prices.
    match set_aside(feed, places.vault, [old, new]).await {
        Ok(note) => found.notes.extend(note),
        Err(e) => found.notes.push(format!(
            "the rename is done, but the saved prices of {} could not be moved out of the way: {e:#}. Run the same \
             command again to move them",
            found.old
        )),
    }
    Ok(found)
}

/// The first day of the daily bars that are saved of `id`. By the index: the files can be gone already, when a
/// move of them was not finished.
fn first_saved(vault: &Vault, id: &InstrumentId) -> Result<Option<i64>> {
    let saved = vault.list_segments(Some(&id.canonical()))?.into_iter();
    let daily = saved.filter(|s| s.kind == SegmentKind::Bars1d);
    Ok(daily.map(|s| s.min_ts_ns).min())
}

/// Move the saved prices of `old` out of the way, if the feed has those days under `new`. The old symbol can go
/// to another company, whose prices must not continue these. Returns what to tell the user.
async fn set_aside(
    feed: &dyn MarketFeed,
    vault: &Path,
    [old, new]: [&InstrumentId; 2],
) -> Result<Option<String>> {
    if !vault.exists() {
        return Ok(None);
    }
    let vault = Vault::open(vault)?;
    let Some(first_ns) = first_saved(&vault, old)? else {
        return Ok(None);
    };
    if !has_history(feed, new, first_ns).await {
        return Ok(Some(format!(
            "the price feed has no prices of {} from {}, so the saved ones of {} stay under that name",
            name(new),
            session_date(old, first_ns),
            name(old)
        )));
    }
    let aside = vault.set_aside_listing(old, first_ns)?;
    Ok(aside.map(|aside| {
        format!(
            "what was saved of {}, also minute bars and recorded prices, is in {} now; prices of {} are downloaded \
             when they are needed",
            name(old),
            aside.display(),
            name(new)
        )
    }))
}

fn text(found: &Found) -> String {
    let mut out = format!("{} becomes {} in:", found.old, found.new);
    for line in &found.booked {
        out += &format!("\n  {line}");
    }
    for note in &found.notes {
        out += &format!("\nnote: {note}");
    }
    out
}

/// Execute `stockwise order rename`.
pub(super) async fn run(
    cfg: &WorkspaceConfig,
    old: &str,
    new: &str,
    yes: bool,
    format: OutputFormat,
) -> Result<()> {
    let (old, new) = (symbols::parse(old)?, symbols::parse(new)?);
    let places = Places {
        papers: &account::all()?,
        holdings: &holdings::folder()?,
        vault: &paper::vault_dir(),
    };
    let mut shown = 0;
    let found = rename(
        &KeylessRouter::new()?,
        cfg,
        &places,
        [&old, &new],
        |found| {
            if format == OutputFormat::Human {
                println!("{}", text(found));
                shown = found.notes.len();
            }
            holdings::agreed(format, yes, "Is this the same share, and rename it?")
        },
    )
    .await?;
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&found)?),
        OutputFormat::Csv => {
            for note in &found.notes {
                eprintln!("note: {note}");
            }
            let names = [&found.old, &found.new].map(|name| crate::cli::csv_escape(name));
            println!("old,new,renamed\n{},{}", names.join(","), found.renamed);
        }
        OutputFormat::Human if found.renamed => {
            for note in &found.notes[shown..] {
                println!("note: {note}");
            }
            println!("Renamed. Cash, quantities and costs are as before.");
        }
        OutputFormat::Human => {
            println!("Nothing was changed. Add `--yes` to rename without a question.");
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "rename_tests.rs"]
mod tests;
