//! Owner-only (0700/0600) directories and files for local trading data.
//!
//! On non-Unix platforms these are plain filesystem calls; access follows the
//! parent directory's permissions there.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Create `dir` and its missing parents owner-only. Directories that already
/// exist are never changed, because StockWise may not have created them.
pub fn create_dir_all(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

fn owner_only_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

/// Create a new owner-only file for writing; fails if `path` exists.
pub fn create_new(path: &Path) -> io::Result<File> {
    owner_only_options().create_new(true).open(path)
}

/// Write `contents` to `path` owner-only, tightening a file that already exists.
pub fn write(path: &Path, contents: &[u8]) -> io::Result<()> {
    tighten(path);
    let mut file = owner_only_options()
        .create(true)
        .truncate(true)
        .open(path)?;
    io::Write::write_all(&mut file, contents)
}

/// Put a file with `contents` in the place of `path` at once, owner-only: a program that reads it meanwhile sees the
/// old file or the new one.
pub fn replace(path: &Path, contents: &[u8]) -> io::Result<()> {
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let (part, mut file) = loop {
        let seq = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let mut candidate = path.as_os_str().to_owned();
        candidate.push(format!(".{}.{nonce}.{seq}.part", std::process::id()));
        let candidate = PathBuf::from(candidate);
        match create_new(&candidate) {
            Ok(file) => break (candidate, file),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    };
    let wrote = io::Write::write_all(&mut file, contents).and_then(|()| file.sync_all());
    drop(file);
    let done = wrote.and_then(|()| fs::rename(&part, path));
    if done.is_err() {
        let _ = fs::remove_file(&part);
    }
    done
}

/// Add `contents` to the end of `path`, creating it owner-only if needed. The whole text goes in at once,
/// so that two programs that add to the same file do not mix their lines.
pub fn append(path: &Path, contents: &[u8]) -> io::Result<()> {
    tighten(path);
    let mut file = owner_only_options().append(true).create(true).open(path)?;
    io::Write::write_all(&mut file, contents)
}

/// Make the SQLite database at `path` owner-only before it is opened, creating
/// it empty if needed. SQLite gives new `-wal`, `-shm` and `-journal` files the
/// mode of the database file, so only leftovers need tightening.
pub fn prepare_sqlite(path: &Path) {
    #[cfg(unix)]
    {
        use std::sync::{Mutex, PoisonError};

        // Closing any descriptor of a database drops this process's SQLite locks
        // on it, so an existing file is never opened here, and no other thread
        // may start using a new one until its descriptor is closed.
        static CREATE: Mutex<()> = Mutex::new(());
        {
            let _guard = CREATE.lock().unwrap_or_else(PoisonError::into_inner);
            // Any failure other than "already exists" is reported by SQLite's own open.
            let _ = create_new(path);
        }
        // SQLite follows a symlinked database and keeps the side files next to the target.
        let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        tighten(&real);
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut side = real.clone().into_os_string();
            side.push(suffix);
            tighten(Path::new(&side));
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Longest wait for another program that creates the same database.
const CREATION_WAIT: Duration = Duration::from_secs(5);

/// Run `set_up`, which turns on write-ahead logging, again while another program holds the database. SQLite
/// waits for a lock by itself, but not for this change of a new file: of two programs that make it at the
/// same moment, the second fails at once.
pub fn set_up_sqlite<E>(
    is_busy: impl Fn(&E) -> bool,
    mut set_up: impl FnMut() -> Result<(), E>,
) -> Result<(), E> {
    let began = Instant::now();
    loop {
        match set_up() {
            Err(err) if is_busy(&err) && began.elapsed() < CREATION_WAIT => {
                std::thread::sleep(Duration::from_millis(10));
            }
            done => return done,
        }
    }
}

/// Remove group and other access from an existing regular file. A failure (for
/// example a file owned by another user) is a warning, printed once per process.
pub fn tighten(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Once;

        static WARNED: Once = Once::new();
        let Ok(meta) = fs::metadata(path) else {
            return;
        };
        let mode = meta.permissions().mode();
        if !meta.is_file() || mode & 0o077 == 0 {
            return;
        }
        if let Err(err) = fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o600)) {
            WARNED.call_once(|| {
                eprintln!(
                    "warning: other users may be able to read {:?}: cannot make it owner-only: {err}",
                    path.display().to_string()
                );
            });
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::PathBuf;

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn loosen(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("stockwise-private-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        loosen(&dir, 0o755);
        dir
    }

    #[test]
    fn new_directories_are_private_and_existing_ones_are_untouched() {
        let base = temp_dir("dirs");
        create_dir_all(&base.join("a/b")).unwrap();
        assert_eq!(mode(&base.join("a")), 0o700);
        assert_eq!(mode(&base.join("a/b")), 0o700);
        assert_eq!(mode(&base), 0o755);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn loose_files_are_tightened_but_directories_and_owner_bits_are_kept() {
        let base = temp_dir("files");
        let file = base.join("f");
        write(&file, b"one").unwrap();
        assert_eq!(mode(&file), 0o600);
        loosen(&file, 0o644);
        write(&file, b"2").unwrap();
        assert_eq!(mode(&file), 0o600);
        assert_eq!(fs::read(&file).unwrap(), b"2");

        loosen(&file, 0o444);
        tighten(&file);
        assert_eq!(mode(&file), 0o400);
        tighten(&base);
        assert_eq!(mode(&base), 0o755);
        tighten(&base.join("missing"));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn sqlite_side_files_are_tightened_next_to_a_symlinked_database() {
        let base = temp_dir("sqlite");
        let link = base.join("link.db");
        symlink(base.join("real.db"), &link).unwrap();
        for name in ["real.db", "real.db-wal", "real.db-shm", "other"] {
            fs::write(base.join(name), b"x").unwrap();
            loosen(&base.join(name), 0o644);
        }
        prepare_sqlite(&link);
        for name in ["real.db", "real.db-wal", "real.db-shm"] {
            assert_eq!(mode(&base.join(name)), 0o600, "{name}");
        }
        assert_eq!(mode(&base.join("other")), 0o644);
        assert_eq!(fs::read(base.join("real.db")).unwrap(), b"x");
        fs::remove_dir_all(&base).unwrap();
    }
}
