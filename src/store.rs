//! Local JSON persistence shared by the portfolio, watchlist, alerts,
//! simulator history, wealth history, and broker config.

use anyhow::{Context, Result};
use serde::{Serialize, de::DeserializeOwned};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Where the data directory is, without creating it: `STOCKWISE_HOME`, then
/// `home` in the config file, then `dirs::data_local_dir()/stockwise`.
pub fn data_dir_location() -> Result<PathBuf> {
    Ok(
        match crate::config::setting("STOCKWISE_HOME", |c| c.home.as_ref()) {
            Some(p) => crate::config::expand_home(&p),
            None => dirs::data_local_dir()
                .context("Cannot determine local data directory (set STOCKWISE_HOME)")?
                .join("stockwise"),
        },
    )
}

/// Directory that holds every StockWise data file (see
/// [`data_dir_location`]), created if missing.
pub fn data_dir() -> Result<PathBuf> {
    let dir = data_dir_location()?;
    ensure_private_dir(&dir)
        .with_context(|| format!("Cannot create data directory {}", dir.display()))?;
    Ok(dir)
}

/// Create `dir` and its missing parents owner-only (0700 on Unix). The data
/// directory holds holdings, cost basis and P&L history, which no other local
/// user should read.
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(dir)
}

/// Create the data directory owner-only, or tighten an existing one that
/// group or others can open (an older StockWise created it 0755). Returns
/// true when an existing directory was tightened.
fn ensure_private_dir(dir: &Path) -> std::io::Result<bool> {
    create_private_dir(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = std::fs::metadata(dir)?;
        if meta.permissions().mode() & 0o077 == 0 {
            return Ok(false);
        }
        // Never change the home directory itself (`STOCKWISE_HOME=~`, or a
        // symlink to it: compare device and inode, not paths), and only touch
        // a directory owned by the same user as the home directory.
        if let Some(home) = dirs::home_dir().and_then(|h| std::fs::metadata(h).ok()) {
            if home.dev() == meta.dev() && home.ino() == meta.ino() {
                return Ok(false);
            }
            if home.uid() != meta.uid() {
                return Ok(false);
            }
        }
        if std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).is_ok() {
            eprintln!(
                "Note: made the data directory {} owner-only (0700); it holds your portfolio.",
                dir.display()
            );
            return Ok(true);
        }
    }
    Ok(false)
}

/// Full path of `file` inside the data directory.
pub fn path(file: &str) -> Result<PathBuf> {
    Ok(data_dir()?.join(file))
}

/// Load `file` from the data directory, or `T::default()` if it does not
/// exist. Reading never creates the data directory: a read-only home (a
/// sandboxed build, a fresh machine) simply has no saved data.
pub fn load<T: DeserializeOwned + Default>(file: &str) -> Result<T> {
    load_from(&data_dir_location()?.join(file))
}

/// Save `value` to `file` in the data directory. See [`save_to`].
pub fn save<T: Serialize>(file: &str, value: &T) -> Result<()> {
    save_to(&path(file)?, value)
}

/// How long [`lock`] waits for another StockWise process before giving up.
const LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// An exclusive lock on one data file, held until it is dropped.
pub struct Lock {
    _file: std::fs::File,
}

/// Take an exclusive lock for read-modify-write of `path`, on `<path>.lock`
/// (the data file itself is replaced by rename, so it can't carry the lock).
/// Waits for another process that holds it; after 30 seconds it fails with a
/// message instead of overwriting that process's change.
pub fn lock(path: &Path) -> Result<Lock> {
    lock_for(path, LOCK_TIMEOUT)
}

/// [`lock`] without waiting: `None` when another process holds it (or it
/// can't be taken), for work that one process at a time is enough to do.
pub fn try_lock(path: &Path) -> Option<Lock> {
    lock_for(path, std::time::Duration::ZERO).ok()
}

fn lock_for(path: &Path, timeout: std::time::Duration) -> Result<Lock> {
    if let Some(dir) = path.parent() {
        create_private_dir(dir)
            .with_context(|| format!("Cannot create directory {}", dir.display()))?;
    }
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    let lock_path = PathBuf::from(name);
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("Cannot open {}", lock_path.display()))?;
    let start = std::time::Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Lock { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) => {
                if start.elapsed() >= timeout {
                    anyhow::bail!(
                        "{} is being updated by another StockWise command (waited {} s). Try again in a moment.",
                        path.display(),
                        timeout.as_secs()
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("Cannot lock {}", lock_path.display()));
            }
        }
    }
}

/// Read-modify-write `file` safely: take its lock, load the current copy,
/// apply `change`, save, unlock. Do slow work (network calls) before calling
/// this and apply only the result inside `change`, so the lock is short and
/// a change another command saved in the meantime is kept.
pub fn update<T, R>(file: &str, change: impl FnOnce(&mut T) -> Result<R>) -> Result<R>
where
    T: DeserializeOwned + Serialize + Default,
{
    update_at(&path(file)?, change)
}

/// [`update`] for a file given by path.
pub fn update_at<T, R>(path: &Path, change: impl FnOnce(&mut T) -> Result<R>) -> Result<R>
where
    T: DeserializeOwned + Serialize + Default,
{
    let _lock = lock(path)?;
    let mut value: T = load_from(path)?;
    let out = change(&mut value)?;
    save_to(path, &value)?;
    Ok(out)
}

pub fn load_from<T: DeserializeOwned + Default>(path: &Path) -> Result<T> {
    // Only a path that is really absent means "nothing saved yet"; one that
    // cannot be checked (a folder above it denies access) is an error.
    if !path
        .try_exists()
        .with_context(|| format!("Cannot check {}", path.display()))?
    {
        return Ok(T::default());
    }
    let data =
        std::fs::read_to_string(path).with_context(|| format!("Cannot read {}", path.display()))?;
    serde_json::from_str(&data).with_context(|| {
        format!(
            "{} is not valid JSON. Fix it, or move it aside to start fresh.",
            path.display()
        )
    })
}

/// Write `value` as pretty JSON without ever leaving a half-written file:
/// write a temp file next to the target, flush it to disk, then rename it over
/// the target. The file is readable by the owner only (0600 on Unix): every
/// data file holds holdings, P&L or credentials.
/// Distinguishes concurrent saves in one process (see [`save_to`]).
static SAVE_SEQ: AtomicU64 = AtomicU64::new(0);

pub fn save_to<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let data = serde_json::to_string_pretty(value)?;
    // Named portfolios live in a subdirectory (`portfolios/NAME.json`).
    if let Some(dir) = path.parent() {
        create_private_dir(dir)
            .with_context(|| format!("Cannot create directory {}", dir.display()))?;
    }
    // A unique name per write, so two saves in one process (two threads, or a
    // save racing a daemon) cannot rename or delete each other's half-written
    // file. The pid keeps processes apart; the sequence keeps writes apart.
    let tmp = path.with_extension(format!(
        "json.{}.{}.tmp",
        std::process::id(),
        SAVE_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    // A leftover temp file would keep its old permissions on reopen.
    let _ = std::fs::remove_file(&tmp);

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let mut f = opts
        .open(&tmp)
        .with_context(|| format!("Cannot write {}", tmp.display()))?;
    f.write_all(data.as_bytes())?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path).with_context(|| format!("Cannot replace {}", path.display()))?;
    Ok(())
}

/// On Unix, tighten `path` to owner-only (0600) if group or others can read
/// it. Returns true if the permissions were changed.
#[cfg(unix)]
pub fn restrict_permissions(path: &Path) -> Result<bool> {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = std::fs::metadata(path) else {
        return Ok(false);
    };
    let mode = meta.permissions().mode();
    if mode & 0o077 == 0 {
        return Ok(false);
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("Cannot restrict permissions on {}", path.display()))?;
    Ok(true)
}

#[cfg(not(unix))]
pub fn restrict_permissions(_path: &Path) -> Result<bool> {
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[cfg(unix)]
    #[test]
    fn load_from_reports_a_path_it_cannot_check() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("sw-store-perm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let locked = base.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        // Missing: the default.
        assert_eq!(
            load_from::<Doc>(&base.join("none.json")).unwrap(),
            Doc::default()
        );
        // Behind a folder with no search permission: an error, not a default.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let denied = std::fs::metadata(locked.join("x"))
            .is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied);
        let r = load_from::<Doc>(&locked.join("state.json"));
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        let _ = std::fs::remove_dir_all(&base);
        // Root can search anything; only check where access is really denied.
        if denied {
            assert!(r.is_err(), "{r:?}");
        }
    }

    #[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
    struct Doc {
        items: Vec<String>,
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("stockwise-store-{}-{}", name, std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_file_loads_default() {
        let dir = temp_dir("missing");
        let doc: Doc = load_from(&dir.join("nope.json")).unwrap();
        assert_eq!(doc, Doc::default());
    }

    #[test]
    fn save_then_load_round_trips_and_leaves_no_temp_file() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("doc.json");
        let doc = Doc {
            items: vec!["AAPL".into(), "M&M.NS".into()],
        };
        save_to(&path, &doc).unwrap();
        assert_eq!(load_from::<Doc>(&path).unwrap(), doc);
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn concurrent_saves_to_one_path_leave_one_whole_document() {
        let dir = temp_dir("save-race");
        let path = dir.join("doc.json");
        // A large value widens the window where two writes share the temp file.
        let big = "x".repeat(1_000_000);
        let threads: Vec<_> = (0..2)
            .map(|t| {
                let path = path.clone();
                let big = big.clone();
                std::thread::spawn(move || {
                    for i in 0..5 {
                        let doc = Doc {
                            items: vec![format!("{t}-{i}"), big.clone()],
                        };
                        save_to(&path, &doc).unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let doc: Doc = load_from(&path).unwrap();
        assert_eq!(doc.items.len(), 2);
        assert_eq!(doc.items[1].len(), big.len());
    }

    #[test]
    fn updates_from_threads_keep_every_change() {
        let dir = temp_dir("update");
        let path = dir.join("doc.json");
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for i in 0..10 {
                        update_at(&path, |doc: &mut Doc| {
                            doc.items.push(format!("{t}-{i}"));
                            // Hold the lock a moment so the writers really overlap.
                            std::thread::sleep(std::time::Duration::from_millis(1));
                            Ok(())
                        })
                        .unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let doc: Doc = load_from(&path).unwrap();
        let mut seen = doc.items.clone();
        seen.sort();
        seen.dedup();
        assert_eq!((doc.items.len(), seen.len()), (80, 80));
    }

    #[test]
    fn a_second_writer_waits_then_fails_with_a_clear_message() {
        let dir = temp_dir("lock-timeout");
        let path = dir.join("doc.json");
        let held = lock(&path).unwrap();
        let err = lock_for(&path, std::time::Duration::from_millis(100))
            .err()
            .expect("the lock is taken")
            .to_string();
        assert!(err.contains("another StockWise command"), "{err}");
        // Once the first writer is done the lock is free again.
        drop(held);
        assert!(lock_for(&path, std::time::Duration::from_millis(100)).is_ok());
    }

    #[test]
    fn try_lock_skips_while_another_holder_has_it() {
        let dir = temp_dir("try-lock");
        let path = dir.join("held.json");
        let first = try_lock(&path).expect("free lock");
        assert!(try_lock(&path).is_none(), "second holder must skip");
        drop(first);
        assert!(try_lock(&path).is_some());
    }

    #[test]
    fn update_changes_the_file_as_it_is_now_and_keeps_it_on_error() {
        let dir = temp_dir("update-fn");
        let path = dir.join("doc.json");
        save_to(
            &path,
            &Doc {
                items: vec!["a".into()],
            },
        )
        .unwrap();
        // The slow part of a command ran on an older copy...
        let stale: Doc = load_from(&path).unwrap();
        // ...while another command saved a change.
        update_at(&path, |d: &mut Doc| {
            d.items.push("b".into());
            Ok(())
        })
        .unwrap();
        // Applying the result of the slow part to the current file keeps both.
        update_at(&path, |d: &mut Doc| {
            d.items.extend(stale.items.iter().map(|i| format!("{i}2")));
            Ok(())
        })
        .unwrap();
        assert_eq!(load_from::<Doc>(&path).unwrap().items, ["a", "b", "a2"]);
        // A failing change saves nothing and releases the lock.
        let err = update_at(&path, |d: &mut Doc| -> Result<()> {
            d.items.clear();
            anyhow::bail!("nope")
        });
        assert!(err.is_err());
        assert_eq!(load_from::<Doc>(&path).unwrap().items.len(), 3);
        assert!(lock_for(&path, std::time::Duration::from_millis(100)).is_ok());
    }

    #[test]
    fn corrupt_file_error_names_the_path() {
        let dir = temp_dir("corrupt");
        let path = dir.join("doc.json");
        std::fs::write(&path, "{ not json").unwrap();
        let err = load_from::<Doc>(&path).unwrap_err().to_string();
        assert!(err.contains("doc.json"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn every_save_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("private");
        // A plain data file (portfolio, watchlist), not only credentials.
        let path = dir.join("portfolio.json");
        save_to(&path, &Doc::default()).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(restrict_permissions(&path).unwrap());
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn data_directories_are_created_and_tightened_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let base = temp_dir("dirmode");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        // New: 0700, nested named-portfolio folders too.
        let new = base.join("home");
        assert!(!ensure_private_dir(&new).unwrap());
        assert_eq!(mode(&new), 0o700);
        save_to(&new.join("portfolios").join("me.json"), &Doc::default()).unwrap();
        assert_eq!(mode(&new.join("portfolios")), 0o700);
        // An existing 0755 directory from an older release is tightened once.
        let old = base.join("old");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(ensure_private_dir(&old).unwrap());
        assert_eq!(mode(&old), 0o700);
        assert!(!ensure_private_dir(&old).unwrap());
    }
}
