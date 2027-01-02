//! Which paper account a command works on: `--account NAME`, and `order account new NAME`.
//!
//! The usual account is `paper.db` in the data folder, as ever. Each other one is a folder of its own,
//! `accounts/NAME/`, with the same files: `paper.db` and what `run` notes beside it. Prices, settings, saved
//! signals, imported holdings and reports belong to no account; see [`shared`].
//!
//! No other place chooses the account. Whoever needs its path asks [`path`].

use super::error::bail_invalid;
use super::{Command, OrderCommand, OutputFormat, run_log};
use anyhow::{Context, Result};
use serde_json::json;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use stockwise_engine::PaperBackplane;
use stockwise_types::InstrumentId;

/// What names the usual account.
pub(super) const USUAL: &str = "usual";
/// Beside the usual account.
pub(super) const FOLDER: &str = "accounts";
const FILE: &str = "paper.db";
const LONGEST: usize = 32;

/// The account of this process, settled before anything opens one.
static CHOSEN: OnceLock<Chosen> = OnceLock::new();

#[derive(Debug, Clone, PartialEq, Eq)]
struct Chosen {
    /// `None` is the usual account.
    name: Option<String>,
    /// Whether the user named it.
    named: bool,
}

/// One paper account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Account {
    /// `None` for the usual one.
    pub(super) name: Option<String>,
    pub(super) path: PathBuf,
}

impl Account {
    fn at(folder: &Path, name: Option<&str>) -> Self {
        let path = match name {
            Some(name) => folder.join(FOLDER).join(name).join(FILE),
            None => folder.join(FILE),
        };
        Self {
            name: name.map(str::to_string),
            path,
        }
    }

    /// As `--account` takes it.
    pub(super) fn id(&self) -> &str {
        self.name.as_deref().unwrap_or(USUAL)
    }

    /// For a sentence: `the usual account` or `the account trend`.
    pub(super) fn text(&self) -> String {
        match &self.name {
            Some(name) => format!("the account {name}"),
            None => "the usual account".to_string(),
        }
    }
}

/// The folder of the usual account.
fn data_folder() -> PathBuf {
    // A test must never see the account of the person who runs it.
    #[cfg(test)]
    return std::env::temp_dir().join(format!("stockwise-no-account-{}", std::process::id()));
    #[cfg(not(test))]
    stockwise_types::folders::data_dir()
}

/// The account that this command works on.
pub(super) fn current() -> Account {
    let name = CHOSEN.get().and_then(|chosen| chosen.name.as_deref());
    Account::at(&data_folder(), name)
}

/// Where its database is.
pub(super) fn path() -> PathBuf {
    current().path
}

/// Whether the user said which account.
pub(super) fn is_named() -> bool {
    CHOSEN.get().is_some_and(|chosen| chosen.named)
}

/// The accounts that a view of all of them shows: the one that the user named, or every one.
pub(super) fn shown() -> Result<Vec<Account>> {
    if is_named() {
        Ok(vec![current()])
    } else {
        all()
    }
}

/// The account in use, for machines, once there are several. `None` as long as there is only the usual one.
pub(super) fn label() -> Option<String> {
    let several = all().is_ok_and(|all| all.len() > 1);
    several.then(|| current().id().to_string())
}

/// A file or folder that belongs to all accounts, beside the usual one.
pub(super) fn shared(name: &str) -> PathBuf {
    data_folder().join(name)
}

/// Every account there is, the usual one first, then by name. The usual one is always in it.
pub(super) fn all() -> Result<Vec<Account>> {
    all_in(&data_folder())
}

pub(super) fn all_in(folder: &Path) -> Result<Vec<Account>> {
    let mut accounts = vec![Account::at(folder, None)];
    let own = folder.join(FOLDER);
    let entries = match std::fs::read_dir(&own) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(accounts),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", own.display())),
    };
    let mut names = BTreeSet::new();
    for entry in entries {
        let name = entry
            .with_context(|| format!("cannot read {}", own.display()))?
            .file_name();
        // Something else that somebody put there is no account.
        if let Some(name) = name.to_str().filter(|name| check_setting(name).is_ok()) {
            names.insert(name.to_string());
        }
    }
    let named = names.iter().map(|name| Account::at(folder, Some(name)));
    accounts.extend(named.filter(|account| account.path.exists()));
    Ok(accounts)
}

/// Why `name` cannot be one of a new account. It becomes the name of a folder, also on Windows and on a Mac, where
/// `Trend` and `trend` are the same.
fn check_name(name: &str) -> std::result::Result<(), String> {
    let fits = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_');
    if name.is_empty() || name.len() > LONGEST || !name.chars().all(fits) {
        return Err(format!(
            "an account has a name of 1 to {LONGEST} lower case letters, digits, `-` or `_`, got `{name}`"
        ));
    }
    let device = |start: &str| {
        name.strip_prefix(start)
            .is_some_and(|n| n.len() == 1 && n != "0" && n.chars().all(|c| c.is_ascii_digit()))
    };
    let reserved = matches!(name, "con" | "prn" | "aux" | "nul") || device("com") || device("lpt");
    if reserved {
        return Err(format!(
            "`{name}` cannot be the name of an account, because Windows keeps it for itself"
        ));
    }
    if name.starts_with('-') {
        return Err(format!(
            "the name of an account cannot begin with `-`, got `{name}`"
        ));
    }
    Ok(())
}

/// Whether settings under `[accounts.NAME]` can be for an account.
pub(super) fn check_setting(name: &str) -> std::result::Result<(), String> {
    if name == USUAL {
        return Err(format!(
            "the settings of the {USUAL} account are under [risk] and [paper]"
        ));
    }
    check_name(name)
}

/// Find the account that the user typed.
fn find(folder: &Path, typed: &str) -> Result<Chosen> {
    let typed = typed.trim();
    let named = |name: Option<&str>| Chosen {
        name: name.map(str::to_string),
        named: true,
    };
    if typed == USUAL {
        return Ok(named(None));
    }
    let accounts = all_in(folder)?;
    if accounts.iter().any(|a| a.name.as_deref() == Some(typed)) {
        return Ok(named(Some(typed)));
    }
    let ids: Vec<_> = accounts.iter().map(Account::id).collect();
    bail_invalid!(
        "there is no account `{typed}`. There are: {}. `stockwise order account new NAME` makes one",
        ids.join(", ")
    )
}

/// Whether `command` works on one paper account.
fn uses_account(command: Option<&Command>) -> bool {
    match command {
        None
        | Some(
            Command::Tui { .. }
            | Command::Run { .. }
            | Command::Pause { .. }
            | Command::Resume { .. }
            | Command::Compare { .. }
            | Command::Report { .. }
            | Command::Dashboard { .. }
            | Command::Mcp { .. }
            | Command::Watch { paper: true, .. }
            | Command::Statusbar { paper: true, .. },
        ) => true,
        // A new symbol of a share holds for every account, and the others are not about a paper account.
        Some(Command::Order { action }) => !matches!(
            action,
            OrderCommand::Rename { .. }
                | OrderCommand::Check { .. }
                | OrderCommand::Confirm { .. }
                | OrderCommand::Account { .. }
        ),
        Some(_) => false,
    }
}

/// Settle for this process which account is used, before anything opens it.
pub(super) fn choose(typed: Option<&str>, command: Option<&Command>) -> Result<()> {
    let Some(typed) = typed else { return Ok(()) };
    if !uses_account(command) {
        bail_invalid!(
            "`--account` is for commands that use one paper account, such as `run`, `order buy` and `compare`"
        );
    }
    let chosen = find(&data_folder(), typed)?;
    let _ = CHOSEN.set(chosen);
    Ok(())
}

/// Make the account `name`. It gets its cash when a currency is first used, so that the settings can be written after
/// this.
fn create(folder: &Path, name: &str) -> Result<Account> {
    if let Err(why) = check_name(name) {
        bail_invalid!("{why}");
    }
    if name == USUAL {
        bail_invalid!("`{USUAL}` is the name of the account that is there already");
    }
    let account = Account::at(folder, Some(name));
    if account.path.exists() {
        bail_invalid!(
            "there is an account `{name}` already, in {}",
            account.path.display()
        );
    }
    PaperBackplane::open(&account.path)
        .with_context(|| format!("cannot make {}", account.path.display()))?;
    Ok(account)
}

/// `stockwise order account`.
#[derive(Debug, Clone, clap::Subcommand)]
pub enum AccountCommand {
    /// Make a paper account with its own cash, holdings, orders and limits.
    ///
    /// Use it with `--account NAME`. `stockwise folder` lists all accounts.
    #[command(after_help = "Example: stockwise order account new trend")]
    New {
        /// Lower case letters, digits, `-` and `_`.
        name: String,
    },
}

/// `stockwise order account new`.
pub(super) fn run(
    AccountCommand::New { name }: &AccountCommand,
    cfg: &super::config::WorkspaceConfig,
    format: OutputFormat,
) -> Result<()> {
    if format == OutputFormat::Csv {
        bail_invalid!("`order account` has no CSV output; use `--json`");
    }
    let account = create(&data_folder(), name)?;
    let cash = cfg.starting_cash_of(Some(name)).of(cfg.currency);
    if format == OutputFormat::Json {
        let made = json!({
            "account": name,
            "path": account.path,
            "starting_cash": { cash.currency.code(): cash.amount },
        });
        println!("{}", serde_json::to_string_pretty(&made)?);
        return Ok(());
    }
    println!(
        "Made the account {name}: {}\n\n\
         It begins with {} {}. For another amount, write this into your settings before you use it:\n\n\
         [accounts.{name}]\ncash = {{ {} = \"{}\" }}\n\n\
         Then: stockwise run STRATEGY --symbols AAPL --account {name}\n\n\
         note: {ADD_UP}",
        account.path.display(),
        cash.amount.normalize(),
        cash.currency.code(),
        cash.currency.code(),
        cash.amount.normalize(),
    );
    Ok(())
}

/// Which account this is, for the first line of a command, once there are several.
pub(super) fn heading(command: Option<&Command>) -> Option<String> {
    let shows = match command {
        Some(Command::Order { .. }) => uses_account(command),
        Some(
            Command::Compare { .. }
            | Command::Pause { .. }
            | Command::Resume { .. }
            | Command::Watch { paper: true, .. },
        ) => true,
        // `run` says it itself, and the others in their own way.
        _ => false,
    };
    let name = shows.then(label).flatten()?;
    Some(format!("Paper account: {name}"))
}

/// What a user of several accounts has to know.
const ADD_UP: &str = "The limits under [risk] count for each account alone, so the losses of several accounts add up. \
                      Only the kill switch stops all of them";

/// What `run` says first, once there are several accounts.
pub(super) fn told_at_start() -> Option<String> {
    label()?;
    Some(format!(
        "note: this `run` trades in {}. {ADD_UP}",
        current().text()
    ))
}

/// Where else `strategy` was started and still holds one of its shares or waits with an order: nobody decides on
/// that any more, unless a `run` is on there too.
pub(super) fn left_elsewhere(strategy: &str) -> Result<Vec<String>> {
    let here = current();
    let mut others = all()?;
    others.retain(|account| *account != here);
    left_in(&others, strategy)
}

fn left_in(others: &[Account], strategy: &str) -> Result<Vec<String>> {
    let mut notes = Vec::new();
    for account in others {
        let Some(paper) = PaperBackplane::look(&account.path)
            .with_context(|| format!("cannot read {}", account.path.display()))?
        else {
            continue;
        };
        let starts = run_log::read_all(&run_log::dir_beside(&account.path))?;
        let own = starts
            .iter()
            .filter(|p| p.settings.name.trim() == strategy.trim());
        let shares: BTreeSet<InstrumentId> = own
            .flat_map(|p| p.settings.ids().unwrap_or_default())
            .map(|id| id.canonical())
            .collect();
        let mut left: BTreeSet<String> = paper
            .positions()?
            .into_iter()
            .filter(|p| shares.contains(&p.instrument.canonical()))
            .map(|p| stockwise_engine::returns::plain_name(&p.instrument))
            .collect();
        let known = BTreeSet::from([strategy.trim().to_string()]);
        for order in paper.open_orders()? {
            let of = stockwise_venues::waiting::strategy_of(&order.client_order_id, &known);
            if of == Some(strategy.trim()) {
                left.insert(stockwise_engine::returns::plain_name(&order.instrument));
            }
        }
        if !left.is_empty() {
            let left: Vec<_> = left.into_iter().collect();
            notes.push(format!(
                "`{}` also ran in {}, which still has a position or orders in {}. This `run` does not touch that, so nobody \
                 decides on it unless a `run` is on there too",
                strategy.trim(),
                account.text(),
                left.join(", ")
            ));
        }
    }
    Ok(notes)
}

#[cfg(test)]
#[path = "account_tests.rs"]
mod tests;
