//! What `alert check` remembers between two starts: how each alert stood, and the messages that did not
//! go out yet. As with the news about signals, a message is kept first and then sent.

use crate::error::EngineError;
use crate::signal_news::CLAIM_NS;
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use std::path::Path;
use std::time::Duration;
use stockwise_types::private_fs;

/// Stored in the file as `PRAGMA user_version`. A file without a table has 0.
const FORMAT: i64 = 1;

/// `told_ns` is set once the target has taken the message. `claimed_ns` keeps a second program from
/// sending it at the same time.
const SCHEMA: &str = "
CREATE TABLE alerts (
    alert    TEXT PRIMARY KEY,
    armed    INTEGER NOT NULL,
    above    INTEGER,
    price_ns INTEGER NOT NULL
);
CREATE TABLE messages (
    id         INTEGER PRIMARY KEY,
    alert      TEXT NOT NULL,
    target     TEXT NOT NULL,
    event      TEXT NOT NULL,
    queued_ns  INTEGER NOT NULL,
    claimed_ns INTEGER,
    told_ns    INTEGER
);
PRAGMA user_version = 1;
";

/// How an alert stood after its last check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlertState {
    /// It fires when its condition is true.
    pub armed: bool,
    /// For `crosses`: whether the price was above the level.
    pub above: Option<bool>,
    /// The time of the last price or bar it was checked on.
    pub price_ns: i64,
}

/// A message that waits to be sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedAlert {
    pub id: i64,
    /// What happened, as it was queued.
    pub event: String,
    pub queued_ns: i64,
}

/// The file with the notes.
pub struct AlertNotes {
    conn: Connection,
}

impl AlertNotes {
    /// Open the notes at `path`. The file is created if needed, readable only by its owner.
    pub fn open(path: &Path) -> Result<Self, EngineError> {
        if let Some(parent) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            private_fs::create_dir_all(parent).map_err(|source| EngineError::Io {
                path: parent.display().to_string(),
                source,
            })?;
        }
        private_fs::prepare_sqlite(path);
        let mut conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        if format(&conn)? == 0 {
            // Another program can create the tables at the same time.
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if format(&tx)? == 0 {
                tx.execute_batch(SCHEMA)?;
            }
            tx.commit()?;
        }
        Ok(Self { conn })
    }

    /// Open the notes at `path` to look at them. `None` when there are none.
    pub fn open_existing(path: &Path) -> Result<Option<Self>, EngineError> {
        if !path.exists() {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        Ok((format(&conn)? != 0).then_some(Self { conn }))
    }

    /// Begin a check. Another program that checks waits until it is saved or dropped, and then sees what
    /// this one found.
    pub fn check(&self) -> Result<AlertCheck<'_>, EngineError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        Ok(AlertCheck(tx))
    }

    /// The oldest message after `after` to `target` about one of `alerts` that did not go out yet. It is this
    /// program's to send: no other one gets it until [`Self::settle`], or for some minutes when this one
    /// is stopped.
    ///
    /// `clock` is read only when no other program can claim. A time from before this one had to wait would be
    /// earlier than a claim made meanwhile.
    pub fn claim(
        &self,
        target: &str,
        alerts: &[String],
        after: i64,
        clock: impl Fn() -> i64,
    ) -> Result<Option<QueuedAlert>, EngineError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let now_ns = clock();
        let mut found = None;
        {
            // A claim from far in the future is from before the clock was set back. One of the next minutes counts:
            // the clock can have been corrected by a little in between.
            let mut query = tx.prepare(
                "SELECT id, event, queued_ns, alert FROM messages
                 WHERE target = ?1 AND told_ns IS NULL AND id > ?2
                   AND (claimed_ns IS NULL OR claimed_ns NOT BETWEEN ?3 AND ?4)
                 ORDER BY id",
            )?;
            let (from_ns, to_ns) = (
                now_ns.saturating_sub(CLAIM_NS),
                now_ns.saturating_add(CLAIM_NS),
            );
            let limits = params![target, after, from_ns, to_ns];
            let mut rows = query.query(limits)?;
            while let Some(row) = rows.next()? {
                if alerts.contains(&row.get(3)?) {
                    found = Some(QueuedAlert {
                        id: row.get(0)?,
                        event: row.get(1)?,
                        queued_ns: row.get(2)?,
                    });
                    break;
                }
            }
        }
        if let Some(message) = &found {
            tx.execute(
                "UPDATE messages SET claimed_ns = ?2 WHERE id = ?1",
                params![message.id, now_ns],
            )?;
        }
        tx.commit()?;
        Ok(found)
    }

    /// Say what became of a claimed message: `told_ns` is when the target took it, or `None` when it did
    /// not, and then it waits for the next start.
    pub fn settle(&self, id: i64, told_ns: Option<i64>) -> Result<(), EngineError> {
        self.conn.execute(
            "UPDATE messages SET told_ns = ?2, claimed_ns = NULL WHERE id = ?1",
            params![id, told_ns],
        )?;
        Ok(())
    }
}

/// A check that nobody else can make at the same time.
pub struct AlertCheck<'a>(Transaction<'a>);

impl AlertCheck<'_> {
    /// How `alert` stood. `None` when it was never checked.
    pub fn state(&self, alert: &str) -> Result<Option<AlertState>, EngineError> {
        let found = self.0.query_row(
            "SELECT armed, above, price_ns FROM alerts WHERE alert = ?1",
            [alert],
            |row| {
                Ok(AlertState {
                    armed: row.get(0)?,
                    above: row.get(1)?,
                    price_ns: row.get(2)?,
                })
            },
        );
        Ok(found.optional()?)
    }

    pub fn note(&self, alert: &str, state: AlertState) -> Result<(), EngineError> {
        self.0.execute(
            "INSERT INTO alerts (alert, armed, above, price_ns) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (alert) DO UPDATE SET armed = ?2, above = ?3, price_ns = ?4",
            params![alert, state.armed, state.above, state.price_ns],
        )?;
        Ok(())
    }

    /// Keep a message about `alert` until `target` has taken it.
    pub fn queue(
        &self,
        alert: &str,
        target: &str,
        event: &str,
        now_ns: i64,
    ) -> Result<(), EngineError> {
        self.0.execute(
            "INSERT INTO messages (alert, target, event, queued_ns) VALUES (?1, ?2, ?3, ?4)",
            params![alert, target, event, now_ns],
        )?;
        Ok(())
    }

    /// Without this nothing of the check is kept.
    pub fn save(self) -> Result<(), EngineError> {
        Ok(self.0.commit()?)
    }
}

fn format(conn: &Connection) -> Result<i64, EngineError> {
    let found = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if found > FORMAT {
        return Err(EngineError::NewerAlertNotes {
            found,
            supported: FORMAT,
        });
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicI64, Ordering};

    const NOW: i64 = 1_772_712_000_000_000_000;

    struct Folder(PathBuf);

    impl Folder {
        fn new(tag: &str) -> Self {
            let name = format!("stockwise-alert-notes-{tag}-{}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn notes(&self) -> AlertNotes {
            AlertNotes::open(&self.0.join("alerts.db")).unwrap()
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_state_is_kept_only_when_the_check_is_saved() {
        let folder = Folder::new("state");
        let notes = folder.notes();
        let state = |armed, above| AlertState {
            armed,
            above,
            price_ns: NOW,
        };
        let check = notes.check().unwrap();
        assert_eq!(check.state("a").unwrap(), None);
        check.note("a", state(true, None)).unwrap();
        drop(check);
        let check = notes.check().unwrap();
        assert_eq!(check.state("a").unwrap(), None);
        check.note("a", state(true, None)).unwrap();
        check.note("a", state(false, Some(true))).unwrap();
        check.save().unwrap();
        let again = folder.notes();
        let kept = again.check().unwrap().state("a").unwrap();
        assert_eq!(kept, Some(state(false, Some(true))));
    }

    #[test]
    fn a_claim_made_while_a_program_waits_for_its_turn_counts() {
        let folder = Folder::new("waits");
        let one = folder.notes();
        let check = one.check().unwrap();
        check.queue("a", "slack", "only", NOW).unwrap();
        check.save().unwrap();
        let time = AtomicI64::new(NOW);
        // More than the clock can be off, so that only the time after the wait is right.
        let later = NOW + 2 * CLAIM_NS;
        std::thread::scope(|scope| {
            let tx = Transaction::new_unchecked(&one.conn, TransactionBehavior::Immediate).unwrap();
            let waits = scope.spawn(|| {
                let clock = || time.load(Ordering::SeqCst);
                let two = folder.notes();
                two.claim("slack", &["a".to_string()], 0, clock).unwrap()
            });
            std::thread::sleep(Duration::from_millis(300));
            tx.execute("UPDATE messages SET claimed_ns = ?1", [later])
                .unwrap();
            time.store(later + 1, Ordering::SeqCst);
            tx.commit().unwrap();
            assert_eq!(waits.join().unwrap(), None);
        });
    }

    #[test]
    fn a_message_belongs_to_one_program_and_waits_until_it_is_taken() {
        let folder = Folder::new("claim");
        let (one, two) = (folder.notes(), folder.notes());
        let check = one.check().unwrap();
        check.queue("a", "slack", "first", NOW).unwrap();
        check.queue("gone", "slack", "not wanted", NOW).unwrap();
        check.queue("a", "slack", "second", NOW).unwrap();
        check.save().unwrap();
        let mine = ["a".to_string()];
        let claim = |notes: &AlertNotes, after, ns| {
            let found = notes.claim("slack", &mine, after, || ns).unwrap();
            found.map(|message| (message.id, message.event))
        };
        let (id, event) = claim(&one, 0, NOW).unwrap();
        assert_eq!(event, "first");
        // Another program gets the next one, and no message of an alert that is not in its settings.
        let (other, event) = claim(&two, 0, NOW + 1).unwrap();
        assert_eq!(event, "second");
        assert_eq!(claim(&two, 0, NOW + 2), None);
        // Refused: it waits. Taken: it is gone for good.
        one.settle(id, None).unwrap();
        two.settle(other, Some(NOW)).unwrap();
        assert_eq!(claim(&two, id, NOW + 3), None);
        assert_eq!(claim(&two, 0, NOW + 3).unwrap().0, id);
        // That program was stopped before it could say what became of it.
        assert_eq!(claim(&one, 0, NOW + 4), None);
        assert_eq!(claim(&one, 0, NOW + 5 + CLAIM_NS).unwrap().0, id);
        // The clock was corrected by a little, and then set back by more than a claim lasts.
        assert_eq!(claim(&two, 0, NOW + 5), None);
        assert_eq!(claim(&two, 0, NOW + 4).unwrap().0, id);
        assert_eq!(one.claim("discord", &mine, 0, || NOW).unwrap(), None);
    }

    #[test]
    fn the_notes_of_a_newer_version_are_refused() {
        let folder = Folder::new("newer");
        folder
            .notes()
            .conn
            .execute_batch("PRAGMA user_version = 2")
            .unwrap();
        let path = folder.0.join("alerts.db");
        for opened in [
            AlertNotes::open(&path).err(),
            AlertNotes::open_existing(&path).err(),
        ] {
            assert!(opened.unwrap().to_string().contains("update stockwise"));
        }
        assert!(
            AlertNotes::open_existing(&folder.0.join("none"))
                .unwrap()
                .is_none()
        );
    }
}
