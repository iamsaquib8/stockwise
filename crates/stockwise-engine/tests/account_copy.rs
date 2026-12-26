//! The copy of the paper account that is saved before its format changes.

use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use stockwise_engine::{EngineError, PaperBackplane};

const NOW: i64 = 7;

/// How to take the additions of a format out again, the newest first. A step ends at its format.
const BACK: [(i64, &str); 7] = [
    (
        6,
        "DROP TABLE splits; DROP TABLE split_checks; DROP TABLE split_notes;",
    ),
    (5, "DROP TABLE listings;"),
    (4, ""),
    (3, "ALTER TABLE orders DROP COLUMN closes_only;"),
    (
        2,
        "DROP TABLE trading_day; DROP TABLE day_start; DROP TABLE clock_doubts; DROP TABLE last_prices;",
    ),
    (1, "ALTER TABLE orders DROP COLUMN limits_checked;"),
    (
        0,
        "ALTER TABLE orders DROP COLUMN currency; ALTER TABLE orders DROP COLUMN cost_model;
         ALTER TABLE orders DROP COLUMN eligible_ns; ALTER TABLE orders DROP COLUMN first_day;
         ALTER TABLE fills DROP COLUMN booked_ns;",
    ),
];

struct Account(PathBuf);

impl Account {
    /// An account of an earlier `format`, with an order, a fill and cash.
    fn old(tag: &str, format: i64) -> Self {
        let name = format!("stockwise-copy-{tag}-{format}-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let account = Self(dir);
        let raw = account.raw();
        raw.execute_batch("PRAGMA journal_mode = WAL;").unwrap();
        raw.execute_batch(include_str!("fixtures/paper_format_5.sql"))
            .unwrap();
        if format > 5 {
            drop(raw);
            drop(account.open());
            for file in account.copies() {
                std::fs::remove_file(file).unwrap();
            }
        }
        let raw = account.raw();
        let from = version(&raw);
        for (reached, sql) in BACK {
            if reached < from && reached >= format {
                raw.execute_batch(&format!("{sql} PRAGMA user_version = {reached};"))
                    .unwrap();
            }
        }
        assert_eq!(version(&raw), format);
        drop(raw);
        account
    }

    fn path(&self) -> PathBuf {
        self.0.join("paper.db")
    }

    fn raw(&self) -> Connection {
        Connection::open(self.path()).unwrap()
    }

    fn open(&self) -> PaperBackplane {
        PaperBackplane::open(&self.path()).unwrap()
    }

    /// Everything beside the account that is not one of SQLite's own files.
    fn copies(&self) -> Vec<PathBuf> {
        let mut found: Vec<_> = std::fs::read_dir(&self.0)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|p| !name(p).starts_with("paper.db"))
            .collect();
        found.sort();
        found
    }
}

impl Drop for Account {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn name(path: &Path) -> String {
    path.file_name().unwrap().to_string_lossy().into_owned()
}

fn version(db: &Connection) -> i64 {
    db.query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap()
}

/// The tables with their columns, and every row of them.
fn content(db: &Connection) -> Vec<String> {
    let mut stmt = db
        .prepare("SELECT name, sql FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap();
    let tables: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let mut out = Vec::new();
    for (table, sql) in tables {
        out.push(sql);
        let mut rows = db
            .prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))
            .unwrap();
        let columns = rows.column_count();
        let mut rows = rows.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            let cells = (0..columns).map(|i| format!("{:?}", row.get_ref(i).unwrap()));
            out.push(format!("{table}: {}", cells.collect::<Vec<_>>().join(", ")));
        }
    }
    out
}

/// Open a copy as an older version would find it, without changing it.
fn look(path: &Path) -> Connection {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap()
}

fn error(account: &Account) -> EngineError {
    match PaperBackplane::open(&account.path()) {
        Ok(_) => panic!("the account was changed without a copy"),
        Err(err) => err,
    }
}

#[test]
fn an_account_of_every_earlier_format_is_copied_whole_before_it_changes() {
    for format in 0..NOW {
        let account = Account::old("every", format);
        let before = content(&account.raw());

        let paper = account.open();
        assert_eq!(version(&account.raw()), NOW);
        assert_eq!(paper.positions().unwrap().len(), 2);
        drop(paper);

        let copies = account.copies();
        let [copy] = &copies[..] else {
            panic!("format {format}: {copies:?}");
        };
        let today: String = account
            .raw()
            .query_row("SELECT date('now', 'localtime')", [], |r| r.get(0))
            .unwrap();
        assert_eq!(name(copy), format!("paper-format-{format}-{today}.db"));
        let db = look(copy);
        assert_eq!(version(&db), format);
        assert_eq!(content(&db), before, "format {format}");
        drop(db);
        // One file is the whole copy, so it can be moved as one.
        assert_eq!(account.copies().len(), 1);

        // Once the format is right there is nothing to save.
        drop(account.open());
        assert_eq!(account.copies().len(), 1);
    }
}

/// The copy is an account again: it opens, and is brought up to date like the first.
#[test]
fn a_copy_put_back_is_the_account_of_before() {
    let account = Account::old("back", 6);
    drop(account.open());
    let copy = account.copies().remove(0);
    let back = Account::old("restored", 6);
    std::fs::copy(copy, back.path()).unwrap();
    let paper = back.open();
    assert_eq!(paper.positions().unwrap().len(), 2);
    assert_eq!(paper.open_orders().unwrap().len(), 1);
}

#[test]
fn the_copy_has_what_another_program_saved_but_has_not_moved_into_the_file_yet() {
    let account = Account::old("wal", 5);
    let other = account.raw();
    other
        .execute_batch(
            "PRAGMA wal_autocheckpoint = 0; INSERT INTO cash VALUES ('EUR:2', '4242.42');",
        )
        .unwrap();
    // It is only in the file beside the account, where a plain copy would miss it.
    let plain = std::fs::read(account.path()).unwrap();
    assert!(!plain.windows(7).any(|w| w == b"4242.42"));
    drop(account.open());
    let cash: String = look(&account.copies()[0])
        .query_row(
            "SELECT amount FROM cash WHERE currency = 'EUR:2'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(cash, "4242.42");
}

/// Nothing falls between the copy and the change: what another program saves is in the copy, or
/// it was saved after the format had changed.
#[test]
fn a_program_that_keeps_writing_loses_nothing_between_the_copy_and_the_change() {
    let account = Account::old("busy", 5);
    let (started, stop) = (AtomicBool::new(false), AtomicBool::new(false));
    let saved_before = std::thread::scope(|s| {
        let writer = s.spawn(|| {
            let mut db = account.raw();
            db.busy_timeout(std::time::Duration::from_secs(10)).unwrap();
            // A slow disk must not hold the lock for long.
            db.execute_batch("PRAGMA synchronous = OFF;").unwrap();
            let mut before = 0_i64;
            for n in 0..200_000_i64 {
                let tx = db
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .unwrap();
                let old = version(&tx) == 5;
                tx.execute(
                    "INSERT INTO orders (client_order_id, venue_order_id, instrument, side, qty,
                         order_type, tif, status, ts_ns)
                     VALUES (?1, 'paper-1', 'AUTO:AAPL', 'BUY', '1', '\"Market\"', '\"Gtc\"',
                         'cancelled', 5)",
                    [format!("made-up-{n}")],
                )
                .unwrap();
                tx.commit().unwrap();
                before += i64::from(old);
                started.store(true, Ordering::Release);
                if stop.load(Ordering::Acquire) {
                    break;
                }
                // SQLite's lock has no queue: without a pause the other side can wait for ever.
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            before
        });
        while !started.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        let opened = PaperBackplane::open(&account.path());
        stop.store(true, Ordering::Release);
        let before = writer.join().unwrap();
        opened.unwrap();
        before
    });
    let copied: i64 = look(&account.copies()[0])
        .query_row(
            "SELECT count(*) FROM orders WHERE client_order_id LIKE 'made-up-%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(copied > 0);
    assert_eq!(copied, saved_before);
}

#[test]
fn an_earlier_copy_is_never_overwritten() {
    let account = Account::old("again", 5);
    drop(account.open());
    let first = account.copies().remove(0);
    std::fs::write(&first, "an earlier copy").unwrap();
    for expected in 2..4 {
        let raw = account.raw();
        raw.execute_batch(
            "DROP TABLE splits; DROP TABLE split_checks; DROP TABLE split_notes;
             DROP TABLE listings; PRAGMA user_version = 5;",
        )
        .unwrap();
        drop(raw);
        drop(account.open());
        assert_eq!(account.copies().len(), expected);
    }
    assert_eq!(std::fs::read(&first).unwrap(), b"an earlier copy");
    let stem = name(&first).replace(".db", "");
    for n in 2..4 {
        let next = account.0.join(format!("{stem}-{n}.db"));
        assert_eq!(version(&look(&next)), 5);
    }
}

#[test]
fn programs_that_open_an_old_account_together_save_one_copy() {
    let account = Account::old("race", 4);
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| account.open());
        }
    });
    assert_eq!(account.copies().len(), 1);
}

#[test]
fn a_new_account_has_no_copy() {
    let account = Account::old("new", 6);
    for file in ["paper.db", "paper.db-wal", "paper.db-shm"] {
        let _ = std::fs::remove_file(account.0.join(file));
    }
    drop(account.open());
    drop(account.open());
    assert_eq!(account.copies(), [] as [PathBuf; 0]);
}

/// The copy is not worth anything while the account still has its old format, and each try would
/// leave one more.
#[test]
fn a_change_that_fails_leaves_no_copy() {
    let account = Account::old("fails", 4);
    account
        .raw()
        .execute(
            "INSERT INTO fills SELECT 9, 'x', 'paper-9', 'LSE:VOD', side, fill_price, fill_qty,
                 fee_amount, 'USD:2', ts_ns, booked_ns FROM fills WHERE id = 2",
            [],
        )
        .unwrap();
    let before = content(&account.raw());
    let err = error(&account);
    assert!(err.to_string().contains("the same share"), "{err}");
    assert_eq!(content(&account.raw()), before);
    assert_eq!(account.copies(), [] as [PathBuf; 0]);
}

/// The change fails at its very end, as on a disk that the copy has filled.
#[test]
fn a_change_that_cannot_be_saved_leaves_no_copy() {
    let account = Account::old("commit", 4);
    let raw = account.raw();
    // The change gives this order the newer name of its share. That adds a row whose reference leads
    // nowhere, which SQLite refuses when the change is saved.
    raw.execute_batch(
        "UPDATE orders SET instrument = 'LSE:VOD' WHERE client_order_id = 'cli-3';
         CREATE TABLE a (id INTEGER PRIMARY KEY);
         CREATE TABLE b (a INTEGER REFERENCES a(id) DEFERRABLE INITIALLY DEFERRED);
         CREATE TRIGGER t AFTER UPDATE OF instrument ON orders BEGIN INSERT INTO b VALUES (9); END;",
    )
    .unwrap();
    drop(raw);
    let before = content(&account.raw());
    let err = error(&account);
    assert!(err.to_string().contains("FOREIGN KEY"), "{err}");
    let raw = account.raw();
    assert_eq!((version(&raw), content(&raw)), (4, before));
    assert_eq!(account.copies(), [] as [PathBuf; 0]);
}

#[test]
fn without_a_copy_the_account_is_not_changed_and_the_error_says_why() {
    let account = Account::old("blocked", 5);
    let before = content(&account.raw());
    let today: String = account
        .raw()
        .query_row("SELECT date('now', 'localtime')", [], |r| r.get(0))
        .unwrap();
    // A folder is where the copy would be written.
    let in_the_way = account
        .0
        .join(format!("paper-format-5-{today}.db.unfinished"));
    std::fs::create_dir_all(in_the_way.join("something")).unwrap();
    let err = error(&account);
    assert!(
        matches!(err, EngineError::PaperCopy { format: 5, .. }),
        "{err:?}"
    );
    let text = err.to_string();
    assert!(text.contains("was not changed"), "{text}");
    assert!(text.contains(".unfinished"), "{text}");
    let raw = account.raw();
    assert_eq!((version(&raw), content(&raw)), (5, before));
}

/// What an interrupted attempt left is not taken for a copy.
#[test]
fn an_unfinished_copy_is_made_again() {
    let account = Account::old("unfinished", 5);
    let before = content(&account.raw());
    let today: String = account
        .raw()
        .query_row("SELECT date('now', 'localtime')", [], |r| r.get(0))
        .unwrap();
    let left = account
        .0
        .join(format!("paper-format-5-{today}.db.unfinished"));
    std::fs::write(&left, "half").unwrap();
    std::fs::write(left.with_extension("unfinished-journal"), "half").unwrap();
    drop(account.open());
    let copies = account.copies();
    assert_eq!(copies.len(), 1, "{copies:?}");
    assert_eq!(content(&look(&copies[0])), before);
}

#[test]
fn a_damaged_account_is_not_changed() {
    let account = Account::old("damaged", 5);
    // A row that breaks the rules of its table, as a damaged disk block would.
    let raw = account.raw();
    raw.execute_batch(
        "CREATE TABLE odd (a TEXT); INSERT INTO odd VALUES (NULL);
         PRAGMA writable_schema = ON;
         UPDATE sqlite_master SET sql = 'CREATE TABLE odd (a TEXT NOT NULL)' WHERE name = 'odd';",
    )
    .unwrap();
    drop(raw);
    let err = error(&account);
    assert!(matches!(err, EngineError::PaperCopy { .. }), "{err:?}");
    assert!(err.to_string().contains("odd"), "{err}");
    assert_eq!(version(&account.raw()), 5);
    assert_eq!(account.copies(), [] as [PathBuf; 0]);
}

#[test]
fn a_copy_to_try_an_order_on_is_brought_up_to_date_without_one_more_copy() {
    let account = Account::old("scratch", 5);
    PaperBackplane::update_scratch(&account.path()).unwrap();
    assert_eq!(version(&account.raw()), NOW);
    assert_eq!(account.copies(), [] as [PathBuf; 0]);
}

#[test]
fn the_account_names_its_copy_only_when_it_was_just_made() {
    let account = Account::old("names", 5);
    let said = account.open().format_change().unwrap().to_string();
    let copy = account.copies().remove(0);
    assert!(said.contains(&copy.display().to_string()), "{said}");
    assert!(
        said.contains("format 5") && said.contains("format 7"),
        "{said}"
    );
    assert_eq!(account.open().format_change(), None);
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn chmod(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn the_copy_is_readable_only_by_its_owner() {
        let account = Account::old("private", 5);
        chmod(&account.path(), 0o644);
        drop(account.open());
        let copy = account.copies().remove(0);
        let mode = std::fs::metadata(copy).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn a_folder_that_cannot_be_written_is_named_and_the_account_stays_as_it_is() {
        let account = Account::old("read-only", 5);
        let before = content(&account.raw());
        // With another program on the account, SQLite can write it. The folder takes no new file.
        for other_program in [true, false] {
            let other = other_program.then(|| {
                let db = account.raw();
                content(&db);
                db
            });
            chmod(&account.0, 0o500);
            let probe = std::fs::write(account.0.join("probe"), "");
            let opened = PaperBackplane::open(&account.path()).map(|_| ());
            chmod(&account.0, 0o700);
            if probe.is_ok() {
                return; // The superuser may write anywhere.
            }
            let text = opened.unwrap_err().to_string();
            assert!(text.contains(&account.0.display().to_string()), "{text}");
            assert!(text.contains("was not changed"), "{text}");
            drop(other);
            let raw = account.raw();
            assert_eq!((version(&raw), &content(&raw)), (5, &before));
            assert_eq!(account.copies(), [] as [PathBuf; 0]);
        }
    }

    #[test]
    fn behind_a_link_the_copy_is_beside_the_account_itself() {
        let account = Account::old("target", 5);
        let folder = Account::old("link", 5);
        std::fs::remove_file(folder.path()).unwrap();
        symlink(account.path(), folder.path()).unwrap();
        drop(folder.open());
        assert_eq!(account.copies().len(), 1);
        assert_eq!(folder.copies(), [] as [PathBuf; 0]);
    }
}
