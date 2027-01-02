//! `folder copy`: save the user's data in a new folder, also while other programs write it. The copy is a
//! folder for `--data-dir`.
//!
//! The order matters. `run` places the orders of a day in the paper account first and notes the day in
//! `run-days` after that. So the notes are copied first and the account last: the account in the copy then has
//! every order that the notes know of. It can have more, and that is what an interrupted start leaves behind,
//! which the next `run --once` finds in the account. The other way round a day could be noted whose orders are
//! missing, and it would be lost.

use super::account::{self, Account};
use super::best_days::BestDays;
use super::config::WorkspaceConfig;
use super::error::bail_invalid;
use super::pause::Pauses;
use super::{OutputFormat, history, holdings, paper, run_days, run_log, signals};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::collections::BTreeSet;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use stockwise_engine::returns::plain_name;
use stockwise_engine::{TestLog, copy_database};
use stockwise_types::{InstrumentId, desk_look, private_fs, watchlists};
use stockwise_vault::{Catalog, SegmentKind, copy_segments};

const DAY_NS: i64 = 86_400 * 1_000_000_000;
/// Yahoo keeps minute bars for so long.
const MINUTE_BARS_NS: i64 = 29 * DAY_NS;
/// How often prices are copied again when another program replaces them meanwhile.
const TRIES: usize = 3;
/// Beside the starts in `run-history`: which share got which new symbol.
const RENAMES: &str = "renames.log";
/// How many symbols the output names.
const SHOWN: usize = 5;

/// Where everything is.
#[derive(Debug, Clone)]
pub(super) struct Places {
    /// The usual paper account.
    pub(super) account: PathBuf,
    /// Those that the user made beside it.
    pub(super) others: Vec<Account>,
    pub(super) signals: PathBuf,
    pub(super) holdings: Option<PathBuf>,
    pub(super) settings: Option<PathBuf>,
    pub(super) vault: PathBuf,
}

impl Places {
    /// Every paper account, and its folder in the copy.
    fn accounts(&self) -> impl Iterator<Item = (&Path, PathBuf)> {
        let others = self.others.iter().map(|a| {
            let folder = Path::new(account::FOLDER).join(a.id());
            (a.path.as_path(), folder)
        });
        std::iter::once((self.account.as_path(), PathBuf::new())).chain(others)
    }
}

/// One thing in the copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct Piece {
    name: &'static str,
    /// Files, or series of prices. A database counts as one.
    count: usize,
}

/// What is said at the end.
#[derive(Debug, Default, Serialize)]
pub(super) struct Report {
    folder: PathBuf,
    copied: Vec<Piece>,
    left_out: Vec<String>,
    notes: Vec<String>,
}

/// A copy that is not whole yet. Until then its folder has another name, so nobody takes it for one.
/// Dropping it removes that folder.
pub(super) struct Draft {
    folder: PathBuf,
    target: PathBuf,
    report: Report,
    done: bool,
}

impl Drop for Draft {
    fn drop(&mut self) {
        if !self.done {
            let _ = fs::remove_dir_all(&self.folder);
        }
    }
}

fn exists(path: &Path) -> Result<bool> {
    // A link that leads nowhere is somebody's file too.
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("cannot look at {}", path.display())),
    }
}

/// `path` with its links followed, as far as it exists.
fn real(path: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut at = path;
    loop {
        if let Ok(real) = fs::canonicalize(at) {
            return rest.iter().rev().fold(real, |path, name| path.join(name));
        }
        let (Some(parent), Some(name)) = (at.parent(), at.file_name()) else {
            return path.to_path_buf();
        };
        rest.push(name);
        at = parent;
    }
}

/// Create a folder that does not exist yet, only for the user.
fn create_new_dir(path: &Path) -> std::io::Result<()> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

impl Draft {
    pub(super) fn begin(target: &Path, places: &Places) -> Result<Self> {
        let target = std::path::absolute(target)
            .with_context(|| format!("cannot use {}", target.display()))?;
        let (Some(parent), Some(name)) = (target.parent(), target.file_name()) else {
            bail_invalid!("{} is no name for a new folder", target.display());
        };
        if exists(&target)? {
            bail_invalid!(
                "{} exists already, and nothing is overwritten. Name a folder that does not exist yet",
                target.display()
            );
        }
        let inside = [
            places.account.parent(),
            places.settings.as_deref().and_then(Path::parent),
        ];
        if inside
            .into_iter()
            .flatten()
            .any(|used| real(&target).starts_with(real(used)))
        {
            bail_invalid!(
                "{} is inside a folder that StockWise uses. Name one outside of it",
                target.display()
            );
        }
        let cannot = || format!("cannot create {}", target.display());
        private_fs::create_dir_all(parent).with_context(cannot)?;
        let mut left = None;
        let mut n = 1_u32;
        let folder = loop {
            let mut unfinished = name.to_owned();
            unfinished.push(".unfinished");
            if n > 1 {
                unfinished.push(format!("-{n}"));
            }
            let folder = parent.join(unfinished);
            // Only one program gets a name, so none removes the folder of another.
            match create_new_dir(&folder) {
                Ok(()) => break folder,
                Err(e) if e.kind() == ErrorKind::AlreadyExists => left = Some(folder),
                Err(e) => return Err(e).with_context(cannot),
            }
            n += 1;
        };
        let mut report = Report {
            folder: target.clone(),
            ..Report::default()
        };
        report.notes.extend(left.map(|left| {
            format!(
                "{} is of another copy that is not whole. If none is being made now, you can delete it",
                left.display()
            )
        }));
        Ok(Self {
            folder,
            target,
            report,
            done: false,
        })
    }

    fn add(&mut self, name: &'static str, count: usize) {
        if count > 0 {
            self.report.copied.push(Piece { name, count });
        }
    }

    /// Copy a file as it is now, readable only by the user. `false` when there is none.
    fn file(&self, from: &Path, to: &Path) -> Result<bool> {
        let bytes = match fs::read(from) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", from.display())),
        };
        let to = self.folder.join(to);
        let parent = to.parent().unwrap_or(&self.folder);
        private_fs::create_dir_all(parent)
            .and_then(|()| private_fs::create_new(&to))
            .and_then(|mut file| {
                file.write_all(&bytes)?;
                file.sync_all()
            })
            .with_context(|| format!("cannot write {}", to.display()))?;
        Ok(true)
    }

    /// Copy the files of a folder that end in `extension`. The rest are locks and drafts of other programs.
    fn files(&self, from: &Path, to: &Path, extension: &str) -> Result<usize> {
        let cannot = || format!("cannot read {}", from.display());
        let entries = match fs::read_dir(from) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e).with_context(cannot),
        };
        let mut count = 0;
        for entry in entries {
            let path = entry.with_context(cannot)?.path();
            let wanted = path.extension().is_some_and(|e| e == extension);
            if let (true, Some(name)) = (wanted && path.is_file(), path.file_name())
                && self.file(&path, &to.join(name))?
            {
                count += 1;
            }
        }
        Ok(count)
    }

    /// Copy and check a database, also while other programs write it.
    fn database(&self, from: &Path, to: impl AsRef<Path>) -> Result<bool> {
        if !exists(from)? || from.metadata().is_ok_and(|about| about.len() == 0) {
            return Ok(false);
        }
        let to = self.folder.join(to);
        let parent = to.parent().unwrap_or(&self.folder);
        private_fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
        copy_database(from, &to).with_context(|| format!("cannot copy {}", from.display()))?;
        Ok(true)
    }

    /// What `run` notes for each account. Before the [accounts](Self::accounts): see the top of this file.
    pub(super) fn notes(&mut self, places: &Places) -> Result<()> {
        let mut copied = 0;
        for (account, to) in places.accounts() {
            // `compare` takes a start for one of another account when the account lacks one of its fills.
            let folder = run_log::dir_beside(account);
            let history = to.join("run-history");
            copied += self.files(&folder, &history, "jsonl")?;
            // New symbols of shares, by which earlier starts are found.
            copied += usize::from(self.file(&folder.join(RENAMES), &history.join(RENAMES))?);
            copied += self.files(&run_days::dir_beside(account), &to.join("run-days"), "json")?;
        }
        self.add("run_notes", copied);
        Ok(())
    }

    /// The paper accounts, after the [notes](Self::notes), and then the pauses of each. A pause is saved before it
    /// cancels orders, so a copy without its orders has the pause: otherwise the strategy would buy again there.
    pub(super) fn accounts(&mut self, places: &Places) -> Result<()> {
        let (mut accounts, mut paused, mut best) = (0, 0, 0);
        for (account, to) in places.accounts() {
            accounts += usize::from(self.database(account, to.join("paper.db"))?);
            // Without it, a strategy could lose as much again in the copy as its limit says. Before the pauses: after a
            // `resume` that only they know of, the best day begins anew, and not the other way round.
            let best_days = BestDays::beside(account);
            best += usize::from(self.file(best_days.path(), &to.join("best-days.json"))?);
            let pauses = Pauses::beside(account);
            paused += usize::from(self.file(pauses.path(), &to.join("paused.json"))?);
        }
        self.add("paper_account", accounts);
        self.add("paused_strategies", paused);
        self.add("best_days", best);
        Ok(())
    }

    /// Everything that does not depend on the account. `recorded` adds the prices that nobody can download
    /// again.
    fn rest(&mut self, places: &Places, recorded: bool, now_ns: i64) -> Result<()> {
        match self.database(&places.signals, "signals.db") {
            Ok(copied) => self.add("saved_signals", usize::from(copied)),
            Err(why) => self.lacks("your saved signals", &why),
        }
        match self.database(&places.signals.with_file_name("screens.db"), "screens.db") {
            Ok(copied) => self.add("saved_screens", usize::from(copied)),
            Err(why) => self.lacks("your saved screens", &why),
        }
        match self.database(&places.account.with_file_name("alerts.db"), "alerts.db") {
            Ok(copied) => self.add("alert_notes", usize::from(copied)),
            Err(why) => self.lacks("the notes of which alerts were told", &why),
        }
        if let Some(folder) = &places.holdings {
            let files = self.files(folder, Path::new("holdings"), "json")?;
            self.add("holdings", files);
        }
        let own = places.signals.with_file_name("figures.json");
        let own = self.file(&own, Path::new("figures.json"))?;
        self.add("company_figures", usize::from(own));
        let lists = places.signals.with_file_name(watchlists::FILE_NAME);
        let lists = self.file(&lists, Path::new(watchlists::FILE_NAME))?;
        self.add("watchlists", usize::from(lists));
        let look = places.signals.with_file_name(desk_look::FILE_NAME);
        let look = self.file(&look, Path::new(desk_look::FILE_NAME))?;
        self.add("desk_look", usize::from(look));
        let log = TestLog::beside(&places.account);
        let log = self.file(log.path(), Path::new("tested.jsonl"))?;
        self.add("tested", usize::from(log));
        let reports = places.account.with_file_name("reports");
        let reports = self.files(&reports, Path::new("reports"), "html")?;
        self.add("reports", reports);
        if let Some(settings) = &places.settings {
            let settings = self.file(settings, Path::new("config.toml"))?;
            self.add("settings", usize::from(settings));
        }
        // In this order: a new try for the outer folder begins with an empty one.
        if let Err(why) = self.recorded_prices(&places.vault, recorded, now_ns) {
            remove(&self.folder.join("vault"))?;
            self.lacks(
                "recorded prices and old minute bars, if there are any",
                &why,
            );
        }
        if let Err(why) = self.own_prices(&places.vault) {
            remove(&self.folder.join("vault/own"))?;
            self.lacks("the prices from your own files", &why);
        }
        Ok(())
    }

    /// Say that something is missing which cannot be read. It must not keep the user from a copy of the account.
    fn lacks(&mut self, what: &str, why: &anyhow::Error) {
        self.report
            .left_out
            .push(format!("{what}, which could not be copied: {why:#}"));
    }

    /// The prices from the user's own files, which are in a vault of their own.
    fn own_prices(&mut self, vault: &Path) -> Result<()> {
        let copied = self.prices(&vault.join("own"), "vault/own", |_, _| true)?;
        self.add("own_prices", copied);
        Ok(())
    }

    /// Prices that were downloaded are left out. Some of them nobody can download again.
    fn recorded_prices(&mut self, vault: &Path, wanted: bool, now_ns: i64) -> Result<()> {
        // Only the copy of the catalog is opened: opening a vault can change it.
        if !self.database(&vault.join("catalog.db"), "vault/catalog.db")? {
            return Ok(());
        }
        let copy = self.folder.join("vault");
        let saved = {
            // Closed again at the end of this block: Windows removes no folder with an open file.
            let catalog = Catalog::open_with_root(&copy.join("catalog.db"), Some(vault))?;
            catalog.list_segments(None)?
        };
        remove(&copy)?;
        let gone: BTreeSet<(InstrumentId, &str)> = saved
            .iter()
            .filter(|s| match s.kind {
                SegmentKind::Ticks | SegmentKind::BookL2 => true,
                // The venues of coins give minute bars of any age.
                SegmentKind::Bars1m => {
                    !s.instrument.is_crypto_pair() && now_ns - s.min_ts_ns > MINUTE_BARS_NS
                }
                SegmentKind::Bars1d => false,
            })
            .map(|s| (s.instrument.clone(), s.kind.as_str()))
            .collect();
        if wanted {
            let keep =
                |id: &InstrumentId, kind: SegmentKind| gone.contains(&(id.clone(), kind.as_str()));
            let copied = self.prices(vault, "vault", keep)?;
            self.add("recorded_prices", copied);
        } else if !gone.is_empty() {
            let names: BTreeSet<String> = gone.iter().map(|(id, _)| plain_name(id)).collect();
            let more = names.len().saturating_sub(SHOWN);
            let names: Vec<String> = names.into_iter().take(SHOWN).collect();
            let more = if more > 0 {
                format!(" and {more} more")
            } else {
                String::new()
            };
            self.report.left_out.push(format!(
                "recorded prices or old minute bars of {}{more}. Nobody can download them again; `--recorded` adds them",
                names.join(", ")
            ));
        }
        Ok(())
    }

    /// Copy the series that `keep` names, and return how many.
    fn prices(
        &mut self,
        from: &Path,
        to: &str,
        keep: impl Fn(&InstrumentId, SegmentKind) -> bool,
    ) -> Result<usize> {
        let folder = self.folder.join(to);
        let mut tries = 0;
        let done = loop {
            if !self.database(&from.join("catalog.db"), Path::new(to).join("catalog.db"))? {
                return Ok(0);
            }
            let done = copy_segments(from, &folder, &keep)
                .with_context(|| format!("cannot copy the prices in {}", from.display()))?;
            tries += 1;
            // Another program can put a new file in the place of one while this copies.
            if done.failed.is_empty() || tries == TRIES {
                break done;
            }
            remove(&folder)?;
        };
        // A damaged file of prices must not keep the user from a copy of the account.
        for (file, why) in &done.failed {
            self.report.notes.push(format!(
                "the {} prices of {} for {} are damaged or missing here, and so they are in the copy: {why}",
                file.kind,
                plain_name(&file.instrument),
                file.period
            ));
        }
        let series = done.copied.iter().map(|s| (&s.instrument, s.kind.as_str()));
        Ok(series.collect::<BTreeSet<_>>().len())
    }

    /// Give the copy its name.
    pub(super) fn finish(mut self) -> Result<Report> {
        if self.report.copied.is_empty() {
            bail_invalid!("there is nothing to copy yet");
        }
        let cannot = || format!("cannot create {}", self.target.display());
        // Renaming would replace an empty folder that somebody made meanwhile.
        if exists(&self.target)? {
            bail!(
                "{} was made by another program meanwhile",
                self.target.display()
            );
        }
        sync(&self.folder).with_context(cannot)?;
        fs::rename(&self.folder, &self.target).with_context(cannot)?;
        self.done = true;
        if let Some(parent) = self.target.parent() {
            // The copy is there. Only a crash of the computer right now could undo its name.
            let _ = sync(parent);
        }
        Ok(std::mem::take(&mut self.report))
    }
}

/// Write the names in a folder to the disk.
fn sync(folder: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    fs::File::open(folder)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = folder;
    Ok(())
}

/// Remove a folder of the unfinished copy.
fn remove(folder: &Path) -> Result<()> {
    match fs::remove_dir_all(folder) {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            Err(e).with_context(|| format!("cannot remove {}", folder.display()))
        }
        _ => Ok(()),
    }
}

/// Copy everything into `target`, a folder that does not exist yet.
fn copy(target: &Path, places: &Places, recorded: bool, now_ns: i64) -> Result<Report> {
    let mut draft = Draft::begin(target, places)?;
    draft.notes(places)?;
    draft.accounts(places)?;
    draft.rest(places, recorded, now_ns)?;
    draft.finish()
}

fn human(report: &Report) -> String {
    let mut out = format!("Saved a copy in {}:\n\n", report.folder.display());
    for piece in &report.copied {
        let (name, unit) = match piece.name {
            "run_notes" => ("notes of `run`", "files"),
            "paused_strategies" => ("list of paused strategies", ""),
            "best_days" => ("best days of your strategies", ""),
            "paper_account" if piece.count > 1 => ("paper accounts", "accounts"),
            "paper_account" => ("paper account", ""),
            "saved_signals" => ("saved signals", ""),
            "saved_screens" => ("saved screens", ""),
            "company_figures" => ("company figures from your own files", ""),
            "alert_notes" => ("alerts that were told", ""),
            "holdings" => ("imported holdings and trades", "files"),
            "watchlists" => ("watchlists", ""),
            "desk_look" => ("the look of the desk", ""),
            "tested" => ("list of your backtests", ""),
            "reports" => ("reports", "files"),
            "settings" => ("settings", ""),
            "own_prices" => ("prices from your own files", "series"),
            _ => ("recorded prices and old minute bars", "series"),
        };
        let count = if unit.is_empty() {
            String::new()
        } else {
            format!(" ({} {unit})", piece.count)
        };
        out.push_str(&format!("  {name}{count}\n"));
    }
    out.push_str("\nNot in it:\n\n");
    for text in &report.left_out {
        out.push_str(&format!("  {text}\n"));
    }
    out.push('\n');
    for note in &report.notes {
        out.push_str(&format!("note: {note}\n"));
    }
    out.push_str(&format!(
        "To look at it: stockwise --data-dir {} order status\n",
        quoted(&report.folder)
    ));
    out
}

/// A path to paste into a shell.
fn quoted(path: &Path) -> String {
    let text = path.display().to_string();
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-".contains(c);
    if text.chars().all(plain) {
        text
    } else if cfg!(windows) {
        format!("\"{text}\"")
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

/// `stockwise folder` with something to do.
#[derive(Debug, Clone, clap::Subcommand)]
pub enum FolderCommand {
    /// Save a copy of the paper account and everything beside it, also while StockWise runs.
    #[command(after_help = "Example: stockwise folder copy ~/stockwise-copy")]
    Copy {
        /// A folder that does not exist yet.
        #[arg(value_name = "NEW FOLDER")]
        target: PathBuf,
        /// Also copy recorded prices and old minute bars, which nobody can download again.
        #[arg(long)]
        recorded: bool,
    },
}

/// `stockwise folder copy`.
pub(super) fn run(
    FolderCommand::Copy { target, recorded }: &FolderCommand,
    config: Option<&Path>,
    format: OutputFormat,
) -> Result<()> {
    if format == OutputFormat::Csv {
        bail_invalid!("`folder copy` has no CSV output; use `--json`");
    }
    // The one in the folder of StockWise. Another one can be somebody else's, and in the copy it would be
    // trusted with the address that messages go to.
    let own = WorkspaceConfig::default_config_paths().into_iter().nth(1);
    let places = Places {
        account: paper::db_path(),
        others: account::all()?.split_off(1),
        signals: signals::log_path(),
        holdings: holdings::folder().ok(),
        settings: own.clone(),
        vault: paper::vault_dir(),
    };
    let mut report = copy(target, &places, *recorded, history::now_ns())?;
    report.left_out.extend([
        "prices that can be downloaded again. StockWise loads them when it needs them".to_string(),
        "broker keys and addresses for alerts that are in the keyring of your system".into(),
        "practice orders that wait for a confirmation, lists of brokers and the cache".into(),
        "strategy files that you wrote. They are where you saved them".into(),
    ]);
    let in_use =
        WorkspaceConfig::path_in_use(config).context("cannot look for the settings file")?;
    if let Some(used) = in_use.filter(|used| own.as_ref() != Some(used)) {
        report.left_out.push(format!(
            "the settings file in use here, {}, because it is not in the folder of StockWise",
            used.display()
        ));
    }
    let private = if cfg!(unix) {
        "it holds private data, and only you can read it"
    } else {
        "it holds private data. Who can read it follows from the folder that it is in"
    };
    report.notes.push(private.into());
    if report.copied.iter().any(|piece| piece.name == "settings") {
        report.notes.push(
            "the settings are copied as they are, also an address in `alert_webhook`, which works like a password"
                .into(),
        );
    }
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        _ => print!("{}", human(&report)),
    }
    Ok(())
}

#[cfg(test)]
#[path = "data_copy_tests.rs"]
mod tests;
