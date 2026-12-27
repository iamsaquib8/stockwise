//! Which days a paper strategy has decided on, so that no two programs trade the same one. One owner-only
//! file per strategy in the folder `run-days` beside the paper account. `run` notes its days there, and
//! `run --once` keeps what it needs for the next start. The paper account itself has the orders and fills.

use crate::cli::error::bail_rejected;
use crate::cli::run_log;
use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use stockwise_types::{InstrumentId, private_fs};
use stockwise_venues::waiting;

/// Everything known of one strategy.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Saved {
    /// By the name of the share, from [`key`].
    pub(super) shares: BTreeMap<String, Share>,
    /// What `run --once` needs to go on, by the shares it trades, from [`keys`].
    pub(super) strategies: BTreeMap<String, Kept>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Share {
    /// Open of the newest daily bar that was decided on, or that came too late for that.
    pub(super) decided_ns: i64,
    /// The strategy's last order in the account when that was noted, for any share. Only later ones can
    /// be of a later day.
    #[serde(default)]
    pub(super) last_order: Option<String>,
    /// Days that `run --once` came too late for, as `2026-12-22`, the oldest first.
    #[serde(default)]
    pub(super) missed: Vec<String>,
}

impl Share {
    pub(super) fn decided(&mut self, open_ns: i64, last_order: Option<String>) {
        self.decided_ns = self.decided_ns.max(open_ns);
        self.last_order = last_order;
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Kept {
    /// When the last start loaded its prices. A later split changes them.
    pub(super) loaded_ns: i64,
    /// The settings of the strategy. With others it cannot go on from `state`.
    pub(super) label: String,
    /// `decided_ns` of each share then.
    pub(super) opens: BTreeMap<String, i64>,
    /// From [`stockwise_engine::Strategy::save`].
    pub(super) state: Option<Value>,
    /// Orders that waited then, by their id in the account, with their share.
    pub(super) orders: BTreeMap<String, InstrumentId>,
    /// How many fills of each of these the strategy had heard of. `state` has them already.
    pub(super) told_fills: BTreeMap<String, usize>,
    /// The order of the account's last fill then. Another account does not have it.
    pub(super) last_fill: Option<String>,
}

/// The one name of a share.
pub(super) fn key(id: &InstrumentId) -> String {
    id.canonical().to_string()
}

pub(super) fn keys(ids: &[InstrumentId]) -> String {
    let mut keys: Vec<_> = ids.iter().map(key).collect();
    keys.sort();
    keys.join(",")
}

/// Where the runs that use the account at `paper_db` keep their files.
pub(super) fn dir_beside(paper_db: &Path) -> PathBuf {
    paper_db.with_file_name("run-days")
}

/// `text` as part of a file name, a different one for each text also where case does not count.
fn file_name(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_' {
            out.push(c);
        } else {
            out.push_str(&format!("%{:x}.", u32::from(c)));
        }
    }
    out
}

/// The gate between starts of `run`, which hold it shared until they have their locks, and a rename, which holds
/// it alone until all is renamed.
fn open_gate(dir: &Path, lock: fn(&File) -> std::io::Result<()>) -> Result<File> {
    let path = dir.join("rename.lock");
    open_lock(&path)
        .and_then(|file| lock(&file).map(|()| file))
        .with_context(|| format!("cannot lock {}", path.display()))
}

/// Say that a `run` which notes no days is on for `ids`, until the answer is dropped. It keeps nobody away but a
/// rename.
pub(super) fn be_on(dir: &Path, strategy: &str, ids: &[InstrumentId]) -> Result<Vec<File>> {
    private_fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let _starting = open_gate(dir, File::lock_shared)?;
    let name = file_name(strategy.trim());
    let locks = ids.iter().map(|id| {
        // No name of a strategy has a dot of its own, see [`file_name`].
        let share = file_name(&key(id).to_lowercase());
        let path = dir.join(format!("{name}.on.{share}.lock"));
        open_lock(&path)
            .and_then(|file| file.lock_shared().map(|()| file))
            .with_context(|| format!("cannot lock {}", path.display()))
    });
    locks.collect()
}

/// Open the lock file at `path`, and create it if there is none.
pub(super) fn open_lock(path: &Path) -> std::io::Result<File> {
    match private_fs::create_new(path) {
        Err(e) if e.kind() == ErrorKind::AlreadyExists => OpenOptions::new().write(true).open(path),
        created => created,
    }
}

/// What is known of `strategy`, without the right to change it. Creates nothing.
pub(super) fn look(dir: &Path, strategy: &str) -> Result<Saved> {
    read_file(&file_of(dir, strategy), DECIDED)
}

fn file_of(dir: &Path, strategy: &str) -> PathBuf {
    dir.join(format!("{}.json", file_name(strategy.trim())))
}

/// What is in `file`, which says `what`. Nothing when it is missing.
pub(super) fn read_file<T: DeserializeOwned + Default>(file: &Path, what: &str) -> Result<T> {
    let cannot = || format!("cannot read {}, which says {what}", file.display());
    match std::fs::read(file) {
        Ok(text) => serde_json::from_slice(&text).with_context(cannot),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e).with_context(cannot),
    }
}

/// Change `file`, which says `what`, one program at a time. After a failure it is as it was.
pub(super) fn change_file<T: DeserializeOwned + Serialize + Default, R>(
    file: &Path,
    what: &str,
    change: impl FnOnce(&mut T) -> Result<R>,
) -> Result<R> {
    let cannot = || format!("cannot write {}", file.display());
    let lock = open_lock(&file.with_extension("writing.lock")).with_context(cannot)?;
    lock.lock().with_context(cannot)?;
    let mut saved = read_file(file, what)?;
    let changed = change(&mut saved)?;
    let draft = file.with_extension("new");
    private_fs::write(&draft, &serde_json::to_vec_pretty(&saved)?).with_context(cannot)?;
    OpenOptions::new()
        .write(true)
        .open(&draft)
        .and_then(|file| file.sync_all())
        .with_context(cannot)?;
    std::fs::rename(&draft, file).with_context(cannot)?;
    // The new name is in the folder, which is written on its own.
    #[cfg(unix)]
    if let Some(dir) = file.parent() {
        File::open(dir)
            .and_then(|dir| dir.sync_all())
            .with_context(cannot)?;
    }
    Ok(changed)
}

/// What the file of a strategy says.
const DECIDED: &str = "which days were decided on";

/// The file of one strategy, and the right to work on some shares with it. Dropping it, or the end of
/// the program in any way, gives that right back.
pub(super) struct Days {
    file: PathBuf,
    _held: Vec<File>,
}

impl Days {
    /// Be the only program that works on these shares with the strategy. `None` when a `run` or another
    /// `run --once` works on all of them, and an error when they leave some that nobody would decide on.
    pub(super) fn claim(dir: &Path, strategy: &str, ids: &[InstrumentId]) -> Result<Option<Self>> {
        let (days, taken) = Self::hold(dir, strategy, ids, File::try_lock)?;
        if taken.is_empty() || taken.len() == ids.len() {
            return Ok(days);
        }
        bail_rejected!(
            "another `run` or `run --once` of `{strategy}` works on {}, and not on the other symbols, so nothing was \
             decided. Start this one without them",
            taken.join(", ")
        )
    }

    /// See [`is_order_of`].
    pub(super) fn is_order_of(&self, strategy: &str, id: &str) -> bool {
        let dir = self.file.parent();
        dir.is_some_and(|dir| is_order_of(dir, strategy, id))
    }

    /// Keep `run --once` away while `run` is on. `None` while one is at work.
    pub(super) fn watch(dir: &Path, strategy: &str, ids: &[InstrumentId]) -> Result<Option<Self>> {
        Ok(Self::hold(dir, strategy, ids, File::try_lock_shared)?.0)
    }

    /// Lock all of `ids`, or none and name those that others hold.
    fn hold(
        dir: &Path,
        strategy: &str,
        ids: &[InstrumentId],
        lock: fn(&File) -> Result<(), TryLockError>,
    ) -> Result<(Option<Self>, Vec<String>)> {
        private_fs::create_dir_all(dir)
            .with_context(|| format!("cannot create {}", dir.display()))?;
        // Not while a share gets a new symbol: this start could be missed there.
        let _starting = open_gate(dir, File::lock_shared)?;
        let name = file_name(strategy.trim());
        // One start at a time, so that two of them do not take a part each.
        let gate = dir.join(format!("{name}.start.lock"));
        let cannot = || format!("cannot lock {}", gate.display());
        let gate = open_lock(&gate).with_context(cannot)?;
        gate.lock().with_context(cannot)?;
        let (mut held, mut taken) = (Vec::new(), Vec::new());
        for id in ids {
            // Symbols are the same in lower case.
            let share = file_name(&key(id).to_lowercase());
            let path = dir.join(format!("{name}.{share}.lock"));
            let cannot = || format!("cannot lock {}", path.display());
            let file = open_lock(&path).with_context(cannot)?;
            match lock(&file) {
                Ok(()) => held.push(file),
                Err(TryLockError::WouldBlock) => taken.push(id.to_string()),
                Err(TryLockError::Error(e)) => return Err(e).with_context(cannot),
            }
        }
        let days = Self {
            file: file_of(dir, strategy),
            _held: held,
        };
        Ok((taken.is_empty().then_some(days), taken))
    }

    pub(super) fn read(&self) -> Result<Saved> {
        read_file(&self.file, DECIDED)
    }

    /// Change the file, one program at a time. After a failure it is as it was.
    pub(super) fn change(&self, change: impl FnOnce(&mut Saved)) -> Result<()> {
        change_file(&self.file, DECIDED, |saved| {
            change(saved);
            Ok(())
        })
    }

    /// Note that `run` decided on the bar of `id` that opened at `open_ns`.
    pub(super) fn note(
        &self,
        id: &InstrumentId,
        open_ns: i64,
        last_order: Option<String>,
    ) -> Result<()> {
        self.change(|saved| {
            let share = saved.shares.entry(key(id)).or_default();
            share.decided(open_ns, last_order);
        })
    }
}

/// Whether `strategy` placed the order `id` in a `run` of the account whose days are in `dir`. A stop of `each` and an
/// order of `each-stop` have the same form: the notes of the start in the id say who was on. When they are gone, it is an
/// order of `each-stop` if there is such a strategy here.
pub(super) fn is_order_of(dir: &Path, strategy: &str, id: &str) -> bool {
    let stop = format!("{strategy}-stop");
    let both = BTreeSet::from([strategy.to_string(), stop.clone()]);
    // The whole name: `each-stop-stop-1` is an order of neither.
    let name = waiting::strategy_order_id(id).and_then(|id| Some(id.rsplit_once('-')?.0));
    let known =
        waiting::strategy_of(id, &both).filter(|_| name.is_some_and(|name| both.contains(name)));
    let Some(name) = known else {
        return false;
    };
    if !name.ends_with("-stop") {
        return true;
    }
    let started_ns = id.strip_prefix("run-").and_then(|id| id.split('-').next());
    let who = started_ns.and_then(|ns| run_log::strategy_at(&run_log::dir_beside(dir), ns));
    match who {
        Some(who) => who == strategy,
        // Whether a strategy with this name has decided on days of this account.
        None => {
            name == strategy
                || !dir
                    .join(format!("{}.json", file_name(stop.trim())))
                    .exists()
        }
    }
}

/// Give a share the new symbol in the files of all strategies, so that no day is decided on twice or left
/// out. It keeps every program away from the two shares until it is dropped.
pub(super) struct Renaming {
    files: Vec<PathBuf>,
    held: Vec<File>,
}

impl Renaming {
    /// `Err` with the name of a share that a program works on. Without `alone` it only looks, and writes
    /// nothing.
    pub(super) fn hold(
        dir: &Path,
        [old, new]: [&InstrumentId; 2],
        alone: bool,
    ) -> Result<std::result::Result<Self, String>> {
        let cannot = || format!("cannot read {}", dir.display());
        let mut all = Self {
            files: Vec::new(),
            held: Vec::new(),
        };
        if alone {
            // One rename at a time, so that the second sees what the first has done. And no `run` starts
            // meanwhile: one with a strategy that is new here has no file yet that could be locked.
            private_fs::create_dir_all(dir)
                .with_context(|| format!("cannot create {}", dir.display()))?;
            all.held.push(open_gate(dir, File::lock)?);
        }
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Ok(all)),
            Err(e) => return Err(e).with_context(cannot),
        };
        let shares = [old, new].map(|id| (id, file_name(&key(id).to_lowercase())));
        let mut strategies = BTreeSet::new();
        for entry in entries {
            let name = entry.with_context(cannot)?.file_name();
            let name = name.to_string_lossy();
            if let Some(strategy) = name.strip_suffix(".json") {
                strategies.insert(strategy.to_string());
                all.files.push(dir.join(&*name));
            }
            for (_, share) in &shares {
                strategies.extend(name.strip_suffix(&format!(".{share}.lock")).map(Into::into));
            }
        }
        for strategy in strategies {
            for (id, share) in &shares {
                let path = dir.join(format!("{strategy}.{share}.lock"));
                let cannot = || format!("cannot lock {}", path.display());
                let file = match OpenOptions::new().write(true).open(&path) {
                    Err(e) if e.kind() == ErrorKind::NotFound => continue,
                    opened => opened.with_context(cannot)?,
                };
                match file.try_lock() {
                    Ok(()) => all.held.push(file),
                    Err(TryLockError::WouldBlock) => return Ok(Err(id.to_string())),
                    Err(TryLockError::Error(e)) => return Err(e).with_context(cannot),
                }
            }
        }
        Ok(Ok(all))
    }

    /// What was decided on for `old` counts for `new`. What a strategy kept for its next start names its
    /// shares in many places, so that goes: it begins anew from the prices and the account, as after a split.
    pub(super) fn rename(&self, [old, new]: [&InstrumentId; 2]) -> Result<()> {
        let [old, new] = [old, new].map(key);
        for file in &self.files {
            let kept_for = |shares: &str| shares.split(',').any(|s| s == old || s == new);
            let saved = read_file::<Saved>(file, DECIDED)?;
            if !saved.shares.contains_key(&old) && !saved.strategies.keys().any(|s| kept_for(s)) {
                continue;
            }
            let days = Days {
                file: file.clone(),
                _held: Vec::new(),
            };
            days.change(|saved| {
                saved.strategies.retain(|shares, _| !kept_for(shares));
                if let Some(before) = saved.shares.remove(&old) {
                    let share = saved.shares.entry(new.clone()).or_default();
                    if before.decided_ns > share.decided_ns {
                        (share.decided_ns, share.last_order) =
                            (before.decided_ns, before.last_order);
                    }
                    share.missed.extend(before.missed);
                    share.missed.sort();
                    share.missed.dedup();
                }
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Without any notes and files.
    #[test]
    fn an_order_of_a_third_strategy_belongs_to_neither() {
        let dir = Path::new("nowhere/run-days");
        for (id, each, stop) in [
            ("run-1-each-1", true, false),
            ("run-1-each-stop-1", true, true),
            ("run-1-each-stop-stop-1", false, true),
            ("run-1-each-stop-stop-stop-1", false, false),
        ] {
            assert_eq!(is_order_of(dir, "each", id), each, "{id}");
            assert_eq!(is_order_of(dir, "each-stop", id), stop, "{id}");
        }
    }

    #[test]
    fn names_of_strategies_do_not_meet_in_one_file() {
        let names = ["sma", "SMA", "sma.", "sma%2e.", "../sma", "s ma", "सम"].map(file_name);
        for (n, name) in names.iter().enumerate() {
            assert!(!name.contains(['/', '\\', ' ']) && !name.starts_with('.'));
            let lower = name.to_lowercase();
            assert!(!names[..n].iter().any(|other| other.to_lowercase() == lower));
        }
    }

    #[test]
    fn a_damaged_file_is_an_error_and_is_not_replaced() {
        let dir = std::env::temp_dir().join(format!("stockwise-days-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ids = ["AAPL".parse().unwrap()];
        let days = Days::claim(&dir, "sma", &ids).unwrap().unwrap();
        days.note(&ids[0], 7, None).unwrap();
        days.note(&ids[0], 5, None).unwrap();
        assert_eq!(days.read().unwrap().shares["AUTO:AAPL"].decided_ns, 7);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&days.file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        std::fs::write(&days.file, "{").unwrap();
        assert!(days.read().is_err() && days.note(&ids[0], 9, None).is_err());
        assert_eq!(std::fs::read_to_string(&days.file).unwrap(), "{");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
