//! `stockwise order rename`: a share that has a new symbol.
//!
//! Yahoo gives the whole history under the new symbol and nothing under the old one, so prices follow by
//! themselves. What is booked does not: the paper account and imported holdings keep the old name, for
//! which there is no price any more. Nobody publishes a list of new symbols that StockWise may read, so the
//! user names both, sees what would change, and agrees.

use crate::cli::config::WorkspaceConfig;
use crate::cli::error::{CliError, bail_invalid, bail_rejected};
use crate::cli::run_days::{self, Renaming};
use crate::cli::{OutputFormat, holdings, own, paper, run_log, symbols};
use anyhow::{Context, Result};
use serde::Serialize;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use stockwise_engine::{PaperBackplane, price_jumped};
use stockwise_types::{Bar, InstrumentId, Price, private_fs};
use stockwise_vault::{SegmentKind, Vault};
use stockwise_venues::history::{DAY_NS, now_ns, session_date};
use stockwise_venues::{KeylessRouter, MarketFeed, ensure_supported};

/// A run writes at least this often that it is still on.
const STILL_ON_NS: i64 = 20 * 60 * 1_000_000_000;

/// Where everything is kept.
struct Places<'a> {
    paper: &'a Path,
    holdings: &'a Path,
    vault: &'a Path,
}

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

/// Whether a `run` that trades `id` is on now.
fn is_running(paper: &Path, id: &InstrumentId, now_ns: i64) -> Result<bool> {
    let starts = run_log::read_all(&run_log::dir_beside(paper))?;
    Ok(starts.iter().any(|past| {
        let symbols = &past.settings.symbols;
        past.stopped_ns.is_none()
            && past.last_ns > now_ns - STILL_ON_NS
            && symbols
                .iter()
                .any(|s| s.parse().is_ok_and(|s: InstrumentId| s == *id))
    }))
}

/// What is booked for `old`, and the last price known of it.
///
/// An error when it cannot be the same share as `new`.
fn in_paper(
    path: &Path,
    [old, new]: [&InstrumentId; 2],
) -> Result<(Option<String>, Option<Price>)> {
    let Some(account) = PaperBackplane::look(path)? else {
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
    let held = account.ledger().position(old).map(|p| p.net_qty());
    let text = format!(
        "paper account: {} held, {fills} fill(s), {orders} waiting order(s)",
        held.unwrap_or_default().normalize()
    );
    let check = account.split_check_of(old)?;
    let last = check.and_then(|c| c.seen.max_by_time(c.looked));
    Ok((Some(text), last))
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

/// The files that a rename changes besides the account, as they were.
struct Before(Vec<(PathBuf, Option<Vec<u8>>)>);

impl Before {
    fn of(places: &Places<'_>) -> Result<Self> {
        let mut paths = vec![run_log::renames_in(&run_log::dir_beside(places.paper))];
        for dir in [places.holdings, &run_days::dir_beside(places.paper)] {
            let entries = match std::fs::read_dir(dir) {
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                entries => entries.with_context(|| format!("cannot read {}", dir.display()))?,
            };
            for entry in entries {
                let path = entry?.path();
                if path.extension().is_some_and(|e| e == "json") {
                    paths.push(path);
                }
            }
        }
        // An import can write this one for the first time.
        paths.push(places.holdings.join(holdings::SYMBOLS));
        let mut files = Vec::new();
        for path in paths {
            let body = match std::fs::read(&path) {
                Err(e) if e.kind() == ErrorKind::NotFound => None,
                body => Some(body.with_context(|| format!("cannot read {}", path.display()))?),
            };
            files.push((path, body));
        }
        Ok(Self(files))
    }

    /// Put back what has changed since.
    fn restore(&self) -> std::io::Result<()> {
        for (path, before) in &self.0 {
            match before {
                None => match std::fs::remove_file(path) {
                    Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
                    _ => {}
                },
                Some(before) if std::fs::read(path).is_ok_and(|now| now == *before) => {}
                Some(before) => {
                    let draft = path.with_extension("back");
                    private_fs::write(&draft, before)?;
                    std::fs::rename(&draft, path)?;
                }
            }
        }
        Ok(())
    }
}

/// Change every place, or none.
fn change(
    places: &Places<'_>,
    held: &Renaming,
    [old, new]: [&InstrumentId; 2],
    in_account: bool,
    now_ns: i64,
) -> Result<()> {
    let before = Before::of(places)?;
    // The account last: with it there the command finds the share again if the program is killed in between,
    // and each of the other steps can be done twice.
    let change = || -> Result<()> {
        run_log::note_rename(&run_log::dir_beside(places.paper), old, new, now_ns)?;
        holdings::rename(places.holdings, old, new, true)?;
        held.rename([old, new])?;
        if in_account {
            PaperBackplane::open(places.paper)?.rename(old, new)?;
        }
        Ok(())
    };
    change().map_err(|error| match before.restore() {
        Ok(()) => error.context("nothing was renamed"),
        Err(why) => error.context(format!(
            "the rename stopped half way, and could not be taken back ({why}); run the same command again"
        )),
    })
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
async fn has_history(feed: &dyn MarketFeed, new: &InstrumentId, first: &Bar) -> bool {
    let from = first.open_ts_ns - DAY_NS;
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
    let now_ns = now_ns();
    // Before a mistyped symbol gets a holding.
    let quote = symbols::suggest(new, feed.fetch_quote(new).await).await?;
    let (paper, last) = in_paper(places.paper, [old, new])?;
    let imported = holdings::rename(places.holdings, old, new, false)?;
    let mut found = Found {
        old: name(old),
        new: name(new),
        booked: paper
            .iter()
            .cloned()
            .chain(imported.iter().cloned())
            .collect(),
        notes: Vec::new(),
        renamed: false,
    };
    if found.booked.is_empty() {
        bail_invalid!(
            "nothing in the paper account or your imported holdings is under {}",
            found.old
        );
    }
    let days = run_days::dir_beside(places.paper);
    let still_on = |share: &str| -> anyhow::Error {
        CliError::Rejected(format!(
            "a `run` with {share} is still on; stop it, rename the share, and start it with {}",
            name(new)
        ))
        .into()
    };
    // `run` on minute bars keeps no days, so only its notes tell of it.
    if is_running(places.paper, old, now_ns)? {
        return Err(still_on(&found.old));
    }
    if let Err(share) = Renaming::hold(&days, [old, new], false)? {
        return Err(still_on(&share));
    }
    if feed.fetch_quote(old).await.is_ok() {
        found.notes.push(format!(
            "the price feed still has a price of {0}. If {0} is another company now and you traded it since, \
             those trades move too, so do not rename it then",
            found.old
        ));
    }
    if let Some(last) = last.filter(|last| price_jumped(*last, quote.last)) {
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
    let held = match Renaming::hold(&days, [old, new], true)? {
        Ok(held) => held,
        Err(share) => return Err(still_on(&share)),
    };
    // The answer can take a while, and it was about what was shown.
    if in_paper(places.paper, [old, new])?.0 != paper
        || holdings::rename(places.holdings, old, new, false)? != imported
    {
        bail_rejected!(
            "what is booked under {} changed while this waited, so nothing was renamed; run the command again",
            found.old
        );
    }
    change(places, &held, [old, new], paper.is_some(), now_ns)?;
    found.renamed = true;
    // The old symbol can go to another company, whose prices must not continue these.
    if places.vault.exists() {
        let vault = Vault::open(places.vault)?;
        let (saved, _) = vault.read_undamaged(old, SegmentKind::Bars1d)?;
        if let Some(first) = saved.first() {
            if has_history(feed, new, first).await {
                if let Some(aside) = vault.set_aside_listing(old)? {
                    found.notes.push(format!(
                        "the saved prices of {} are in {} now; those of {} are downloaded when they are needed",
                        found.old,
                        aside.display(),
                        found.new
                    ));
                }
            } else {
                found.notes.push(format!(
                    "the price feed has no prices of {} from {}, so the saved ones of {} stay under that name",
                    found.new,
                    session_date(old, first.open_ts_ns),
                    found.old
                ));
            }
        }
    }
    Ok(found)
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
        paper: &paper::db_path(),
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
