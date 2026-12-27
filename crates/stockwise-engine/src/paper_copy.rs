//! Checked copies of databases: that of the paper account before its format changes, and those of a copy of
//! the user's data.

use crate::error::EngineError;
use crate::paper::{file_state, read_only_connection};
use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, OpenFlags};
use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use stockwise_types::private_fs;

/// Save the account at `path`, which has `format`, beside it, and return where. An earlier copy is
/// never overwritten.
///
/// The caller holds the write lock of the account until the format has changed. So the copy has all
/// that other programs saved before, and no two programs make one at the same time.
pub(crate) fn save(path: &Path, format: i64, current: i64) -> Result<PathBuf, EngineError> {
    let account = real_path(path);
    let mut target = account.clone();
    write(&account, format, &mut target).map_err(|why| EngineError::PaperCopy {
        format,
        current,
        path: target.display().to_string(),
        why: why.to_string(),
    })
}

/// Where the account is. SQLite keeps its helper files there too, and not beside a link.
fn real_path(path: &Path) -> PathBuf {
    let is_link = fs::symlink_metadata(path).is_ok_and(|about| about.is_symlink());
    let real = is_link.then(|| fs::canonicalize(path).ok()).flatten();
    real.unwrap_or_else(|| path.to_path_buf())
}

/// `target` is always the file being worked on, for an error to name.
fn write(
    account: &Path,
    format: i64,
    target: &mut PathBuf,
) -> Result<PathBuf, Box<dyn Error + Send + Sync>> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let from = Connection::open_with_flags(account, flags)?;
    let day: String = from.query_row("SELECT date('now', 'localtime')", [], |r| r.get(0))?;
    let mut stem = account.file_stem().unwrap_or_default().to_owned();
    stem.push(format!("-format-{format}-{day}"));
    let done = free_name(account, &stem)?;
    // Until it is checked it has another name, so an interrupted copy is not taken for a whole one.
    *target = with_suffix(&done, ".unfinished");
    remove(target)?;
    let made = copy(&from, target, format);
    if made.is_err() {
        let _ = remove(target);
    }
    made?;
    fs::rename(&target, &done)?;
    Ok(done)
}

/// Copy the SQLite database at `path` to `target`, a new file that only the user can read, and check it.
/// Other programs can write to the database meanwhile: the copy has one state of it. The database keeps its
/// format and is not changed. After a failure there is no `target`.
pub fn copy_database(path: &Path, target: &Path) -> Result<(), EngineError> {
    const TRIES: usize = 10;
    let failed = |why: Box<dyn Error + Send + Sync>| EngineError::Io {
        path: path.display().to_string(),
        source: io::Error::other(why),
    };
    let mut last = "another program is changing it right now; try again".into();
    for _ in 0..TRIES {
        let (from, plain_file) = read_only_connection(path)?;
        let format = from.query_row("PRAGMA user_version", [], |r| r.get(0));
        let made = format
            .map_err(Into::into)
            .and_then(|format| copy(&from, target, format));
        // Read without locks, because nobody had it open. Somebody may have since.
        let current =
            plain_file.is_none_or(|(path, before)| before.is_some() && before == file_state(&path));
        match made {
            Ok(()) if current => return Ok(()),
            Err(why) if why.is::<io::Error>() => {
                // Such as a target that exists, which is not ours to remove, or a full disk.
                return Err(failed(why));
            }
            made => {
                remove(target).map_err(|e| failed(e.into()))?;
                if let Err(why) = made {
                    last = why;
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    Err(failed(last))
}

fn free_name(account: &Path, stem: &OsString) -> io::Result<PathBuf> {
    let mut n = 1_u32;
    loop {
        let mut name = stem.clone();
        if n > 1 {
            name.push(format!("-{n}"));
        }
        name.push(".db");
        let path = account.with_file_name(name);
        // A link that leads nowhere is somebody's file too.
        match fs::symlink_metadata(&path) {
            Ok(_) => n += 1,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(path),
            Err(e) => return Err(e),
        }
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// Remove a file that is no whole copy. SQLite would apply a journal left beside it to the next one.
fn remove(unfinished: &Path) -> io::Result<()> {
    for suffix in ["-journal", "-wal", "-shm", ""] {
        match fs::remove_file(with_suffix(unfinished, suffix)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

fn copy(from: &Connection, target: &Path, format: i64) -> Result<(), Box<dyn Error + Send + Sync>> {
    drop(private_fs::create_new(target)?);
    let mut to = Connection::open(target)?;
    let step = Backup::new(from, &mut to)?.step(-1)?;
    if step != StepResult::Done {
        return Err("another program has locked the account".into());
    }
    // One plain file, which can be moved and read without helper files beside it.
    to.pragma_update_and_check(None, "journal_mode", "DELETE", |_| Ok(()))?;
    to.close().map_err(|(_, e)| e)?;

    // Read again from the disk.
    let copy = Connection::open_with_flags(target, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let found: i64 = copy.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if found != format {
        return Err(format!("the copy has format {found}").into());
    }
    let result: String = copy.query_row("PRAGMA integrity_check(1)", [], |r| r.get(0))?;
    if result != "ok" {
        return Err(format!("the copy did not pass SQLite's check: {result}").into());
    }
    Ok(())
}

/// Why SQLite cannot open the account at `path`: most often it may not create its files beside it.
pub(crate) fn explain(path: &Path, err: rusqlite::Error) -> EngineError {
    let account = real_path(path);
    let probe = with_suffix(&account, &format!(".probe-{}", std::process::id()));
    match private_fs::create_new(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            err.into()
        }
        Err(source) => EngineError::PaperFolder {
            path: account.parent().unwrap_or(&account).display().to_string(),
            source,
        },
    }
}
