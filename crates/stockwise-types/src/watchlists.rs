//! Watchlists that the desk, the CLI and AI apps change, saved in `watchlists.json` in the data folder.
//!
//! The `[[groups]]` of the settings file are where lists start. The first change to any list copies every
//! list of the settings into the file, and from then on the file decides their symbols, names and order. A
//! group that is added to the settings later is shown after the saved lists, until it is changed too. A list
//! that was deleted stays deleted, although the settings still have it.

use crate::folders;
use crate::instrument::InstrumentId;
use crate::private_fs;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// The name of the file in the data folder.
pub const FILE_NAME: &str = "watchlists.json";
/// The newest format this build reads. It is written only when there are notes, so that an older StockWise
/// refuses such a file and does not lose them.
pub const FORMAT_VERSION: u32 = 2;
/// The format of a file without notes.
const WITHOUT_NOTES: u32 = 1;
/// Longer names do not fit on the desk.
pub const MOST_NAME_CHARS: usize = 40;
/// Longer notes do not fit on one line of the desk.
pub const MOST_NOTE_CHARS: usize = 200;
/// Longer lists are not quoted in time.
pub const MOST_SYMBOLS: usize = 200;

/// Where the lists are saved. `STOCKWISE_DATA_DIR` moves it with everything else.
#[must_use]
pub fn path() -> PathBuf {
    folders::data_dir().join(FILE_NAME)
}

/// One watchlist: a name and its symbols in the order the user gave them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Watchlist {
    /// Shown as the group on the desk.
    pub name: String,
    /// Each listing once.
    pub symbols: Vec<InstrumentId>,
}

impl Watchlist {
    /// A list of `symbols`, each listing once.
    #[must_use]
    pub fn new(name: impl Into<String>, symbols: Vec<InstrumentId>) -> Self {
        Self {
            name: name.into(),
            symbols: InstrumentId::one_per_listing(symbols),
        }
    }
}

/// Why a list cannot be read, saved or changed.
#[derive(Debug, thiserror::Error)]
pub enum WatchlistError {
    /// The file could not be read or written.
    #[error("cannot {doing} {}: {source}", .path.display())]
    Io {
        doing: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    /// The file is there but is no list of watchlists.
    #[error("{} is damaged: {why}. Fix or delete it; your settings file is unchanged", .path.display())]
    Damaged { path: PathBuf, why: String },
    /// A newer StockWise wrote it.
    #[error(
        "{} has format {found}, and this StockWise reads format {FORMAT_VERSION} at most. Update StockWise",
        .path.display()
    )]
    Newer { path: PathBuf, found: u32 },
    /// There is no list of that name.
    #[error("there is no watchlist `{name}`{}", known(.names))]
    NoSuchList { name: String, names: Vec<String> },
    /// A list of that name is there already.
    #[error("there is already a watchlist `{0}`")]
    Exists(String),
    /// The name cannot be used.
    #[error("`{name}` cannot name a watchlist: {why}")]
    BadName { name: String, why: &'static str },
    /// The list would be too long.
    #[error("`{name}` would have {count} symbols, and a watchlist has {MOST_SYMBOLS} at most")]
    TooLong { name: String, count: usize },
    /// The note cannot be saved.
    #[error("this note cannot be saved: {0}")]
    BadNote(&'static str),
}

fn known(names: &[String]) -> String {
    if names.is_empty() {
        "; there are no watchlists yet".to_string()
    } else {
        format!("; there are {}", names.join(", "))
    }
}

/// What a change did, for the one who asked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changed {
    /// Symbols that were added or removed.
    pub done: Vec<InstrumentId>,
    /// Symbols that were in the list already, or were not in it.
    pub unchanged: Vec<InstrumentId>,
}

/// The watchlists as saved, and which groups of the settings they have taken over.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedWatchlists {
    /// 2 when written with notes, and 1 without.
    #[serde(default = "without_notes")]
    pub format_version: u32,
    /// In the order of the desk.
    #[serde(default)]
    pub lists: Vec<Watchlist>,
    /// The names of the settings groups that were copied in. The settings no longer change them.
    #[serde(default)]
    pub from_settings: Vec<String>,
    /// What the user wrote about a symbol, whatever lists it is in. Private: no AI app gets to see them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub notes: BTreeMap<InstrumentId, String>,
}

const fn without_notes() -> u32 {
    WITHOUT_NOTES
}

impl SavedWatchlists {
    /// The lists in `path`; none when there is no file.
    pub fn load(path: &Path) -> Result<Self, WatchlistError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::empty()),
            Err(source) => {
                return Err(WatchlistError::Io {
                    doing: "read",
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        let damaged = |why: String| WatchlistError::Damaged {
            path: path.to_path_buf(),
            why,
        };
        // The format first, so that a newer file is not called damaged.
        let value: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| damaged(e.to_string()))?;
        let found = value
            .get("format_version")
            .and_then(serde_json::Value::as_u64);
        if let Some(found) = found
            && found > u64::from(FORMAT_VERSION)
        {
            return Err(WatchlistError::Newer {
                path: path.to_path_buf(),
                found: u32::try_from(found).unwrap_or(u32::MAX),
            });
        }
        let mut saved: Self = serde_json::from_value(value).map_err(|e| damaged(e.to_string()))?;
        for list in &mut saved.lists {
            list.symbols = InstrumentId::one_per_listing(std::mem::take(&mut list.symbols));
        }
        Ok(saved)
    }

    /// No list yet.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            format_version: WITHOUT_NOTES,
            lists: Vec::new(),
            from_settings: Vec::new(),
            notes: BTreeMap::new(),
        }
    }

    /// Write the lists to `path` at once: a program that reads it meanwhile sees the old lists or the new ones.
    pub fn save(&self, path: &Path) -> Result<(), WatchlistError> {
        let io_error = |doing, source| WatchlistError::Io {
            doing,
            path: path.to_path_buf(),
            source,
        };
        if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            private_fs::create_dir_all(dir).map_err(|e| io_error("create the folder of", e))?;
        }
        let mut out = self.clone();
        out.format_version = if out.notes.is_empty() {
            WITHOUT_NOTES
        } else {
            FORMAT_VERSION
        };
        let mut text = serde_json::to_string_pretty(&out)
            .map_err(|e| io_error("write", io::Error::other(e)))?;
        text.push('\n');
        static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let (part, mut file) = loop {
            let seq = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let mut candidate = path.as_os_str().to_owned();
            candidate.push(format!(".{}.{nonce}.{seq}.part", std::process::id()));
            let candidate = PathBuf::from(candidate);
            match private_fs::create_new(&candidate) {
                Ok(file) => break (candidate, file),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(io_error("write", e)),
            }
        };
        let wrote = io::Write::write_all(&mut file, text.as_bytes()).and_then(|()| file.sync_all());
        drop(file);
        if let Err(e) = wrote {
            let _ = std::fs::remove_file(&part);
            return Err(io_error("write", e));
        }
        std::fs::rename(&part, path).map_err(|e| {
            let _ = std::fs::remove_file(&part);
            io_error("write", e)
        })
    }

    /// The lists to show: the saved ones, then the groups of `settings` that were never copied in.
    #[must_use]
    pub fn merged(&self, settings: &[Watchlist]) -> Vec<Watchlist> {
        let mut all = self.lists.clone();
        for group in settings {
            let copied = self
                .from_settings
                .iter()
                .any(|name| same(name, &group.name));
            if !copied && self.position(&group.name).is_none() {
                all.push(group.clone());
            }
        }
        all
    }

    /// Whether `name` is a group of `settings` that the file has not taken over, so that the settings still
    /// decide it.
    #[must_use]
    pub fn from_settings_only(&self, settings: &[Watchlist], name: &str) -> bool {
        settings.iter().any(|group| same(&group.name, name))
            && !self.from_settings.iter().any(|copied| same(copied, name))
    }

    /// Take over the groups of `settings` that are new, after the lists already saved.
    fn adopt(&mut self, settings: &[Watchlist]) {
        for group in settings {
            if self
                .from_settings
                .iter()
                .any(|name| same(name, &group.name))
            {
                continue;
            }
            self.from_settings.push(group.name.clone());
            if self.position(&group.name).is_none() {
                self.lists.push(group.clone());
            }
        }
    }

    fn position(&self, name: &str) -> Option<usize> {
        let exact = self.lists.iter().position(|list| list.name == name);
        exact.or_else(|| self.lists.iter().position(|list| same(&list.name, name)))
    }

    fn find(&self, name: &str) -> Result<usize, WatchlistError> {
        self.position(name)
            .ok_or_else(|| WatchlistError::NoSuchList {
                name: name.to_string(),
                names: self.lists.iter().map(|list| list.name.clone()).collect(),
            })
    }

    /// Start a list called `name` with `symbols`, after the others.
    pub fn create(
        &mut self,
        settings: &[Watchlist],
        name: &str,
        symbols: Vec<InstrumentId>,
    ) -> Result<(), WatchlistError> {
        let name = check_name(name)?;
        self.adopt(settings);
        if self.position(&name).is_some() {
            return Err(WatchlistError::Exists(name));
        }
        let list = Watchlist::new(name.clone(), symbols);
        too_long(&name, list.symbols.len())?;
        self.lists.push(list);
        Ok(())
    }

    /// Add `symbols` to the end of the list `name`. Returns the name as saved, and what was added.
    pub fn add(
        &mut self,
        settings: &[Watchlist],
        name: &str,
        symbols: &[InstrumentId],
    ) -> Result<(String, Changed), WatchlistError> {
        self.adopt(settings);
        let at = self.find(name)?;
        let list = &mut self.lists[at];
        let mut changed = Changed::default();
        for id in symbols {
            if list.symbols.contains(id) || changed.done.contains(id) {
                changed.unchanged.push(id.clone());
            } else {
                changed.done.push(id.clone());
            }
        }
        too_long(&list.name, list.symbols.len() + changed.done.len())?;
        list.symbols.extend(changed.done.iter().cloned());
        Ok((list.name.clone(), changed))
    }

    /// Take `symbols` out of the list `name`. Returns the name as saved, and what was removed.
    pub fn remove(
        &mut self,
        settings: &[Watchlist],
        name: &str,
        symbols: &[InstrumentId],
    ) -> Result<(String, Changed), WatchlistError> {
        self.adopt(settings);
        let at = self.find(name)?;
        let list = &mut self.lists[at];
        let mut changed = Changed::default();
        for id in symbols {
            if list.symbols.contains(id) && !changed.done.contains(id) {
                changed.done.push(id.clone());
            } else {
                changed.unchanged.push(id.clone());
            }
        }
        list.symbols.retain(|id| !changed.done.contains(id));
        Ok((list.name.clone(), changed))
    }

    /// Delete the list `name`. Returns it.
    pub fn delete(
        &mut self,
        settings: &[Watchlist],
        name: &str,
    ) -> Result<Watchlist, WatchlistError> {
        self.adopt(settings);
        let at = self.find(name)?;
        Ok(self.lists.remove(at))
    }

    /// Call the list `from` `to`. Returns the old name as saved.
    pub fn rename(
        &mut self,
        settings: &[Watchlist],
        from: &str,
        to: &str,
    ) -> Result<String, WatchlistError> {
        let to = check_name(to)?;
        self.adopt(settings);
        let at = self.find(from)?;
        if self.position(&to).is_some_and(|other| other != at) {
            return Err(WatchlistError::Exists(to));
        }
        Ok(std::mem::replace(&mut self.lists[at].name, to))
    }

    /// Write `text` about `id`, or forget the note when that is empty. Returns the note from before. The lists stay
    /// as they are, and the symbol need not be in one.
    pub fn set_note(
        &mut self,
        id: &InstrumentId,
        text: &str,
    ) -> Result<Option<String>, WatchlistError> {
        let text = text.trim();
        if text.chars().any(char::is_control) {
            return Err(WatchlistError::BadNote("it has more than one line"));
        }
        if text.chars().count() > MOST_NOTE_CHARS {
            return Err(WatchlistError::BadNote("it is longer than 200 characters"));
        }
        Ok(if text.is_empty() {
            self.notes.remove(id)
        } else {
            self.notes.insert(id.canonical(), text.to_string())
        })
    }

    /// Move the list `name` by `by` places, as far as it goes. Returns its new place, from 0.
    pub fn shift(
        &mut self,
        settings: &[Watchlist],
        name: &str,
        by: isize,
    ) -> Result<usize, WatchlistError> {
        self.adopt(settings);
        let at = self.find(name)?;
        let last = self.lists.len() - 1;
        let to = at.saturating_add_signed(by).min(last);
        let list = self.lists.remove(at);
        self.lists.insert(to, list);
        Ok(to)
    }
}

/// Names differ by more than capitals, so that `Core` and `core` are not two lists on the desk.
#[must_use]
pub fn same(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b) || a.to_lowercase() == b.to_lowercase()
}

/// `name` as it is saved, or why it cannot name a list.
pub fn check_name(name: &str) -> Result<String, WatchlistError> {
    let bad = |why| WatchlistError::BadName {
        name: name.to_string(),
        why,
    };
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(bad("it is empty"));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(bad("it has a control character"));
    }
    if trimmed.chars().count() > MOST_NAME_CHARS {
        return Err(bad("it is longer than 40 characters"));
    }
    Ok(trimmed.to_string())
}

fn too_long(name: &str, count: usize) -> Result<(), WatchlistError> {
    if count > MOST_SYMBOLS {
        return Err(WatchlistError::TooLong {
            name: name.to_string(),
            count,
        });
    }
    Ok(())
}

/// When `path` last changed, to notice a change made by another program. `None` when there is no file.
#[must_use]
pub fn changed_at(path: &Path) -> Option<(SystemTime, u64)> {
    let about = std::fs::metadata(path).ok()?;
    Some((about.modified().ok()?, about.len()))
}

/// Wait until no other program changes the lists at `path`. Dropping the file, or the end of the program in any
/// way, lets the next one in. The lock has a file of its own, because saving puts a new file in place of the lists.
fn lock(path: &Path) -> io::Result<File> {
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        private_fs::create_dir_all(dir)?;
    }
    let mut beside = path.as_os_str().to_owned();
    beside.push(".lock");
    let beside = PathBuf::from(beside);
    match private_fs::create_new(&beside) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let file = File::options().write(true).open(&beside)?;
    file.lock()?;
    Ok(file)
}

/// Read the lists at `path`, change them with `edit` and save them, unless `edit` fails. One program at a time
/// does this, so that the desk, a command and an AI app do not undo the changes of each other.
pub fn change<T>(
    path: &Path,
    edit: impl FnOnce(&mut SavedWatchlists) -> Result<T, WatchlistError>,
) -> Result<T, WatchlistError> {
    let _alone = lock(path).map_err(|source| WatchlistError::Io {
        doing: "lock",
        path: path.to_path_buf(),
        source,
    })?;
    let mut saved = SavedWatchlists::load(path)?;
    let answer = edit(&mut saved)?;
    saved.save(path)?;
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(symbol: &str) -> InstrumentId {
        symbol.parse().unwrap()
    }

    fn ids(symbols: &[&str]) -> Vec<InstrumentId> {
        symbols.iter().map(|s| id(s)).collect()
    }

    fn settings() -> Vec<Watchlist> {
        vec![
            Watchlist::new("core", ids(&["AAPL", "TCS.NS"])),
            Watchlist::new("crypto", ids(&["BINANCE:BTCUSDT"])),
        ]
    }

    fn names(lists: &[Watchlist]) -> Vec<&str> {
        lists.iter().map(|l| l.name.as_str()).collect()
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "stockwise-watchlists-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join(FILE_NAME)
    }

    #[test]
    fn without_a_file_the_settings_groups_are_the_lists() {
        let saved = SavedWatchlists::load(Path::new("/nonexistent/watchlists.json")).unwrap();
        assert_eq!(saved.merged(&settings()), settings());
    }

    #[test]
    fn a_new_list_comes_after_those_of_the_settings() {
        let mut saved = SavedWatchlists::empty();
        saved
            .create(&settings(), "bse-smallcaps", ids(&["SHILCTECH.BO"]))
            .unwrap();
        let all = saved.merged(&settings());
        assert_eq!(names(&all), ["core", "crypto", "bse-smallcaps"]);
        assert_eq!(saved.from_settings, ["core", "crypto"]);
    }

    #[test]
    fn a_name_is_taken_whatever_its_capitals() {
        let mut saved = SavedWatchlists::empty();
        let err = saved.create(&settings(), "CORE", vec![]).unwrap_err();
        assert!(matches!(err, WatchlistError::Exists(_)), "{err}");
        let err = saved.create(&settings(), "  ", vec![]).unwrap_err();
        assert!(matches!(err, WatchlistError::BadName { .. }), "{err}");
        let long = "x".repeat(41);
        assert!(saved.create(&settings(), &long, vec![]).is_err());
    }

    #[test]
    fn adding_keeps_each_listing_once_and_says_what_was_there() {
        let mut saved = SavedWatchlists::empty();
        let (name, changed) = saved
            .add(&settings(), "Core", &ids(&["NSE:TCS", "NVDA", "NVDA"]))
            .unwrap();
        assert_eq!(name, "core");
        assert_eq!(changed.done, ids(&["NVDA"]));
        assert_eq!(changed.unchanged, ids(&["TCS.NS", "NVDA"]));
        let core = &saved.merged(&settings())[0];
        assert_eq!(core.symbols, ids(&["AAPL", "TCS.NS", "NVDA"]));
    }

    #[test]
    fn removing_says_what_was_not_in_the_list() {
        let mut saved = SavedWatchlists::empty();
        let (_, changed) = saved
            .remove(&settings(), "core", &ids(&["AAPL", "MSFT"]))
            .unwrap();
        assert_eq!(changed.done, ids(&["AAPL"]));
        assert_eq!(changed.unchanged, ids(&["MSFT"]));
        assert_eq!(saved.merged(&settings())[0].symbols, ids(&["TCS.NS"]));
    }

    #[test]
    fn a_deleted_settings_group_stays_deleted_and_a_new_one_appears() {
        let mut saved = SavedWatchlists::empty();
        saved.delete(&settings(), "crypto").unwrap();
        assert_eq!(names(&saved.merged(&settings())), ["core"]);
        let mut more = settings();
        more.push(Watchlist::new("metals", ids(&["GC=F"])));
        assert_eq!(names(&saved.merged(&more)), ["core", "metals"]);
        assert!(saved.from_settings_only(&more, "metals"));
        assert!(!saved.from_settings_only(&more, "core"));
    }

    #[test]
    fn renaming_and_moving_change_the_order_of_the_desk() {
        let mut saved = SavedWatchlists::empty();
        saved.create(&settings(), "ai", vec![]).unwrap();
        assert_eq!(saved.rename(&settings(), "core", "india").unwrap(), "core");
        assert_eq!(saved.shift(&settings(), "ai", -5).unwrap(), 0);
        assert_eq!(saved.shift(&settings(), "india", 9).unwrap(), 2);
        assert_eq!(names(&saved.merged(&settings())), ["ai", "crypto", "india"]);
        let err = saved.rename(&settings(), "ai", "Crypto").unwrap_err();
        assert!(matches!(err, WatchlistError::Exists(_)), "{err}");
        let err = saved.delete(&settings(), "nope").unwrap_err();
        assert_eq!(
            err.to_string(),
            "there is no watchlist `nope`; there are ai, crypto, india"
        );
    }

    #[test]
    fn a_list_has_two_hundred_symbols_at_most() {
        let mut saved = SavedWatchlists::empty();
        let many: Vec<InstrumentId> = (0..201).map(|n| id(&format!("S{n}"))).collect();
        let err = saved.create(&[], "big", many.clone()).unwrap_err();
        assert!(matches!(err, WatchlistError::TooLong { .. }), "{err}");
        saved.create(&[], "big", many[..200].to_vec()).unwrap();
        assert!(saved.add(&[], "big", &many[200..]).is_err());
        assert_eq!(saved.lists[0].symbols.len(), 200);
    }

    #[test]
    fn saved_lists_read_back_the_same() {
        let path = scratch("round-trip");
        change(&path, |saved| {
            saved.create(&settings(), "ai", ids(&["NVDA", "NETWEB.BO"]))
        })
        .unwrap();
        let back = SavedWatchlists::load(&path).unwrap();
        assert_eq!(back.format_version, WITHOUT_NOTES);
        assert_eq!(names(&back.lists), ["core", "crypto", "ai"]);
        assert_eq!(back.lists[2].symbols, ids(&["NVDA", "NETWEB.BO"]));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"AUTO:NETWEB.BO\""), "{text}");
        assert!(changed_at(&path).is_some());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_note_belongs_to_the_symbol_and_outlives_its_lists() {
        let path = scratch("notes");
        let note = |symbol: &str, text: &str| {
            change(&path, |saved| saved.set_note(&id(symbol), text)).unwrap()
        };
        assert_eq!(note("NSE:TCS", "  wait for the results "), None);
        let saved = SavedWatchlists::load(&path).unwrap();
        assert_eq!(saved.format_version, 2);
        assert_eq!(saved.notes[&id("TCS.NS")], "wait for the results");
        // A note is no change of a list: the settings still decide those.
        assert_eq!(saved.lists, []);
        assert!(saved.from_settings_only(&settings(), "core"));

        change(&path, |saved| saved.delete(&settings(), "core")).unwrap();
        let before = note("TCS.NS", "");
        assert_eq!(before.as_deref(), Some("wait for the results"));
        // Without notes an older StockWise can read the file again.
        let saved = SavedWatchlists::load(&path).unwrap();
        assert_eq!(saved.format_version, 1);
        assert!(!std::fs::read_to_string(&path).unwrap().contains("notes"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_note_is_one_line_of_two_hundred_characters_at_most() {
        let mut saved = SavedWatchlists::empty();
        saved.set_note(&id("AAPL"), &"₹".repeat(200)).unwrap();
        for bad in ["x".repeat(201), "two\nlines".to_string()] {
            let err = saved.set_note(&id("AAPL"), &bad).unwrap_err();
            assert!(matches!(err, WatchlistError::BadNote(_)), "{err}");
        }
        assert_eq!(saved.notes[&id("AAPL")], "₹".repeat(200));
    }

    #[test]
    fn a_failed_change_saves_nothing() {
        let path = scratch("failed");
        let err = change(&path, |saved| saved.delete(&[], "nope")).unwrap_err();
        assert!(matches!(err, WatchlistError::NoSuchList { .. }));
        assert!(!path.exists());
    }

    #[test]
    fn changes_at_the_same_moment_are_all_kept() {
        let path = scratch("together");
        change(&path, |saved| saved.create(&[], "ai", Vec::new())).unwrap();
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|threads| {
            for n in 0..8 {
                let (path, start) = (&path, &start);
                threads.spawn(move || {
                    start.wait();
                    for m in 0..10 {
                        let symbol = id(&format!("S{n}X{m}"));
                        change(path, |saved| saved.add(&[], "ai", &[symbol])).unwrap();
                    }
                });
            }
        });
        let saved = SavedWatchlists::load(&path).unwrap();
        assert_eq!(saved.lists[0].symbols.len(), 80);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_newer_or_damaged_file_is_not_overwritten() {
        let path = scratch("newer");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"format_version": 3, "lists": 5}"#).unwrap();
        let err = SavedWatchlists::load(&path).unwrap_err();
        assert!(
            matches!(err, WatchlistError::Newer { found: 3, .. }),
            "{err}"
        );
        std::fs::write(&path, r#"{"lists": [{"name": "x", "symbols": ["A:B:C"]}]}"#).unwrap();
        let err = change(&path, |saved| saved.create(&[], "y", vec![])).unwrap_err();
        assert!(matches!(err, WatchlistError::Damaged { .. }), "{err}");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("A:B:C"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn save_uses_unique_durable_temp_file_and_cleans_up_on_error() {
        let path = scratch("atomic-temp");
        let mut saved = SavedWatchlists::empty();
        saved.create(&settings(), "ai", ids(&["NVDA"])).unwrap();
        saved.save(&path).unwrap();
        saved.save(&path).unwrap();

        let dir = path.parent().unwrap();
        let entries: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, [FILE_NAME]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Rename onto an existing directory fails; no .part file may remain.
        let as_dir = dir.join("blocked-target");
        std::fs::create_dir_all(&as_dir).unwrap();
        assert!(saved.save(&as_dir).is_err());
        let leftovers: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".part"))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");

        let _ = std::fs::remove_dir_all(dir);
    }
}
