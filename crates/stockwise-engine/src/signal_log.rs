//! The log of signals: what a rule said about a share on a day, saved when it was said. Entries are
//! only added. Nothing here changes or deletes one, and the file refuses it too, so that a later look
//! at how the signals turned out counts all of them as they were.

use crate::error::EngineError;
use crate::signal::Answer;
use chrono::NaiveDate;
use rusqlite::{Connection, OpenFlags, ToSql, TransactionBehavior, params};
use rust_decimal::Decimal;
use serde::Serialize;
use std::path::Path;
use std::time::Duration;
use stockwise_types::{Currency, InstrumentId, private_fs};

/// Stored in the file as `PRAGMA user_version`. A file without a table has 0.
const FORMAT: i64 = 1;

const SCHEMA: &str = "
CREATE TABLE signals (
    id             INTEGER PRIMARY KEY,
    made_at_ns     INTEGER NOT NULL,
    day            TEXT NOT NULL,
    since          TEXT,
    instrument     TEXT NOT NULL,
    currency       TEXT NOT NULL,
    answer         TEXT NOT NULL,
    close          TEXT NOT NULL,
    official_close INTEGER NOT NULL,
    source         TEXT NOT NULL,
    strategy       TEXT NOT NULL,
    settings       TEXT NOT NULL,
    settings_hash  TEXT NOT NULL,
    version        TEXT NOT NULL,
    UNIQUE (settings_hash, instrument, day)
);
CREATE TRIGGER signals_stay BEFORE UPDATE ON signals
    BEGIN SELECT RAISE(ABORT, 'a saved signal never changes'); END;
CREATE TRIGGER signals_are_kept BEFORE DELETE ON signals
    BEGIN SELECT RAISE(ABORT, 'a saved signal never changes'); END;
PRAGMA user_version = 1;
";

/// What a rule said about one share after one trading day.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    /// When it was saved, which is after its prices were loaded.
    pub made_at_ns: i64,
    /// The last finished day, at the exchange of the share.
    pub day: NaiveDate,
    /// The day the answer dates from, as [`crate::read_answer`] gives it. For ENTER and EXIT it is
    /// before `day` while the order waits, because too little was traded.
    pub since: Option<NaiveDate>,
    /// The share under its canonical name.
    pub instrument: InstrumentId,
    pub currency: Currency,
    /// Never [`Answer::NoAnswer`].
    pub answer: Answer,
    /// The close of `day` as it was known then.
    pub close: Decimal,
    /// Whether that close was the official one.
    pub official_close: bool,
    /// Where the prices are from, such as `yahoo`.
    pub source: String,
    /// The name of the rule, which is not part of what makes it the same rule.
    pub strategy: String,
    /// The settings in effect and their hash, from [`crate::TomlStrategySpec::signal_settings`].
    pub settings: String,
    pub settings_hash: String,
    /// The version of StockWise that made the signal.
    pub version: String,
}

/// What became of an entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum Saved {
    /// It is in the log now.
    New,
    /// The log had this answer for the rule, share and day.
    Same,
    /// The log had another answer, and keeps it.
    Differs { first: Answer },
}

/// The file with the signals.
pub struct SignalLog {
    pub(crate) conn: Connection,
}

impl SignalLog {
    /// Open the log at `path` to add to it. It is created if needed, readable only by its owner.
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
            // Another program can create the table at the same time.
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if format(&tx)? == 0 {
                tx.execute_batch(SCHEMA)?;
            }
            tx.commit()?;
        }
        Ok(Self { conn })
    }

    /// Open the log at `path` to look at it. `None` when nothing was ever saved.
    pub fn open_existing(path: &Path) -> Result<Option<Self>, EngineError> {
        if !path.exists() {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        Ok((format(&conn)? != 0).then_some(Self { conn }))
    }

    /// Save `entry`, unless the log has one of the same rule, share and day.
    pub fn add(&self, entry: &LogEntry) -> Result<Saved, EngineError> {
        if let Answer::NoAnswer(_) = entry.answer {
            return Err(EngineError::InvalidParameter {
                name: "answer",
                detail: "NO ANSWER is not a signal".into(),
            });
        }
        let instrument = entry.instrument.canonical().to_string();
        let added = self.conn.execute(
            "INSERT INTO signals (made_at_ns, day, since, instrument, currency, answer, close,
                official_close, source, strategy, settings, settings_hash, version)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT (settings_hash, instrument, day) DO NOTHING",
            params![
                entry.made_at_ns,
                entry.day.to_string(),
                entry.since.map(|day| day.to_string()),
                instrument,
                entry.currency.code(),
                entry.answer.key(),
                entry.close.to_string(),
                entry.official_close,
                entry.source,
                entry.strategy,
                entry.settings,
                entry.settings_hash,
                entry.version,
            ],
        )?;
        if added == 1 {
            return Ok(Saved::New);
        }
        let first: String = self.conn.query_row(
            "SELECT answer FROM signals WHERE settings_hash = ?1 AND instrument = ?2 AND day = ?3",
            params![entry.settings_hash, instrument, entry.day.to_string()],
            |row| row.get(0),
        )?;
        let first = answer(&first)?;
        Ok(if first == entry.answer {
            Saved::Same
        } else {
            Saved::Differs { first }
        })
    }

    /// All entries. Those of the newest day come first.
    pub fn entries(&self) -> Result<Vec<LogEntry>, EngineError> {
        self.select("", params![])
    }

    /// The entries of one rule and share, the newest day first.
    pub fn of_share(
        &self,
        settings_hash: &str,
        id: &InstrumentId,
    ) -> Result<Vec<LogEntry>, EngineError> {
        let share = "WHERE settings_hash = ?1 AND instrument = ?2";
        self.select(share, params![settings_hash, id.canonical().to_string()])
    }

    fn select(&self, only: &str, values: &[&dyn ToSql]) -> Result<Vec<LogEntry>, EngineError> {
        let mut query = self.conn.prepare(&format!(
            "SELECT made_at_ns, day, since, instrument, currency, answer, close, official_close,
                source, strategy, settings, settings_hash, version
             FROM signals {only} ORDER BY day DESC, id DESC"
        ))?;
        let mut rows = query.query(values)?;
        let mut entries = Vec::new();
        while let Some(row) = rows.next()? {
            let text = |column| row.get::<_, String>(column);
            let since: Option<String> = row.get(2)?;
            entries.push(LogEntry {
                made_at_ns: row.get(0)?,
                day: read(&text(1)?)?,
                since: since.as_deref().map(read).transpose()?,
                instrument: read(&text(3)?)?,
                currency: read(&text(4)?)?,
                answer: answer(&text(5)?)?,
                close: read(&text(6)?)?,
                official_close: row.get(7)?,
                source: text(8)?,
                strategy: text(9)?,
                settings: text(10)?,
                settings_hash: text(11)?,
                version: text(12)?,
            });
        }
        Ok(entries)
    }
}

/// The format of the file, 0 when it has no table yet.
fn format(conn: &Connection) -> Result<i64, EngineError> {
    let found = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if found > FORMAT {
        return Err(EngineError::NewerSignalLog {
            found,
            supported: FORMAT,
        });
    }
    Ok(found)
}

fn unreadable(text: &str) -> EngineError {
    EngineError::InvalidParameter {
        name: "saved signal",
        detail: format!("`{text}` cannot be read"),
    }
}

pub(crate) fn read<T: std::str::FromStr>(text: &str) -> Result<T, EngineError> {
    text.parse().map_err(|_| unreadable(text))
}

pub(crate) fn answer(key: &str) -> Result<Answer, EngineError> {
    Answer::from_key(key).ok_or_else(|| unreadable(key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Answer;
    use rust_decimal_macros::dec;
    use std::path::PathBuf;

    struct Folder(PathBuf);

    impl Folder {
        fn new(tag: &str) -> Self {
            let name = format!("stockwise-signal-log-{tag}-{}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn file(&self) -> PathBuf {
            self.0.join("signals.db")
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn day(text: &str) -> NaiveDate {
        text.parse().unwrap()
    }

    fn entry(symbol: &str, on: &str, answer: Answer) -> LogEntry {
        LogEntry {
            made_at_ns: 1_772_712_000_123_456_789,
            day: day(on),
            since: Some(day("2026-03-02")),
            instrument: symbol.parse().unwrap(),
            currency: "INR".parse().unwrap(),
            answer,
            close: dec!(1234.5678901234567890),
            official_close: false,
            source: "yahoo".into(),
            strategy: "quick".into(),
            settings: "sma_cross fast=2 slow=3".into(),
            settings_hash: "abc".into(),
            version: "0.9.0".into(),
        }
    }

    #[test]
    fn an_entry_comes_back_as_it_was_saved() {
        let folder = Folder::new("back");
        let log = SignalLog::open(&folder.file()).unwrap();
        let mut never = entry("TCS.NS", "2026-03-05", Answer::Out);
        never.since = None;
        never.official_close = true;
        for wanted in [entry("INFY.NS", "2026-03-05", Answer::Enter), never] {
            assert_eq!(log.add(&wanted).unwrap(), Saved::New);
            let entries = log.entries().unwrap();
            assert_eq!(entries[0], wanted);
            // The text has every digit, which `==` on decimals does not show.
            assert_eq!(entries[0].close.to_string(), "1234.5678901234567890");
        }
    }

    #[test]
    fn the_first_answer_of_a_day_stays() {
        let folder = Folder::new("first");
        let log = SignalLog::open(&folder.file()).unwrap();
        let first = entry("INFY.NS", "2026-03-05", Answer::Enter);
        assert_eq!(log.add(&first).unwrap(), Saved::New);
        let mut later = first.clone();
        later.made_at_ns += 1;
        later.close = dec!(1);
        assert_eq!(log.add(&later).unwrap(), Saved::Same);
        later.answer = Answer::Exit;
        let first_was = Saved::Differs {
            first: Answer::Enter,
        };
        assert_eq!(log.add(&later).unwrap(), first_was);
        assert_eq!(log.entries().unwrap(), [first]);
    }

    #[test]
    fn another_rule_share_or_day_is_another_signal() {
        let folder = Folder::new("another");
        let log = SignalLog::open(&folder.file()).unwrap();
        let first = entry("INFY.NS", "2026-03-05", Answer::Enter);
        let mut rule = first.clone();
        rule.settings_hash = "def".into();
        let share = entry("TCS.NS", "2026-03-05", Answer::Enter);
        let next = entry("INFY.NS", "2026-03-06", Answer::Enter);
        for entry in [&first, &rule, &share, &next] {
            assert_eq!(log.add(entry).unwrap(), Saved::New);
        }
        // A share has one entry under all its names, and the name of a rule is not part of the rule.
        let mut renamed = entry("NSE:INFY", "2026-03-05", Answer::Enter);
        renamed.strategy = "other".into();
        assert_eq!(log.add(&renamed).unwrap(), Saved::Same);
        assert_eq!(log.entries().unwrap().len(), 4);
        assert_eq!(log.entries().unwrap()[0], next);
    }

    #[test]
    fn no_answer_is_no_signal() {
        let folder = Folder::new("none");
        let log = SignalLog::open(&folder.file()).unwrap();
        let none = entry("INFY.NS", "2026-03-05", Answer::NoAnswer("why".into()));
        assert!(log.add(&none).is_err());
        assert_eq!(log.entries().unwrap(), []);
    }

    #[test]
    fn two_programs_at_once_keep_one() {
        let folder = Folder::new("both");
        let path = folder.file();
        let start = std::sync::Barrier::new(2);
        let news: usize = std::thread::scope(|scope| {
            let threads = [Answer::Enter, Answer::Exit].map(|answer| {
                let (path, start) = (&path, &start);
                scope.spawn(move || {
                    start.wait();
                    // The file is created by both at once too.
                    let log = SignalLog::open(path).unwrap();
                    let add = |n: u32| {
                        let mut one = entry("INFY.NS", "2026-03-05", answer.clone());
                        one.settings_hash = n.to_string();
                        log.add(&one).unwrap()
                    };
                    (0..50).filter(|n| add(*n) == Saved::New).count()
                })
            });
            threads.map(|thread| thread.join().unwrap()).iter().sum()
        });
        assert_eq!(news, 50);
        let log = SignalLog::open(&path).unwrap();
        assert_eq!(log.entries().unwrap().len(), 50);
    }

    #[test]
    fn the_file_itself_refuses_a_change() {
        let folder = Folder::new("change");
        let log = SignalLog::open(&folder.file()).unwrap();
        let first = entry("INFY.NS", "2026-03-05", Answer::Enter);
        log.add(&first).unwrap();
        for sql in ["UPDATE signals SET answer = 'exit'", "DELETE FROM signals"] {
            let refused = log.conn.execute(sql, []).unwrap_err().to_string();
            assert!(
                refused.contains("a saved signal never changes"),
                "{refused}"
            );
        }
        assert_eq!(log.entries().unwrap(), [first]);
    }

    #[test]
    fn a_newer_file_is_refused_and_not_touched() {
        let folder = Folder::new("newer");
        let conn = Connection::open(folder.file()).unwrap();
        conn.execute_batch("CREATE TABLE later (x); PRAGMA user_version = 2;")
            .unwrap();
        drop(conn);
        let before = std::fs::read(folder.file()).unwrap();
        for error in [
            SignalLog::open(&folder.file()).err().unwrap(),
            SignalLog::open_existing(&folder.file()).err().unwrap(),
        ] {
            let want =
                "the signal log has format 2, but this version reads up to 1; update stockwise";
            assert_eq!(error.to_string(), want);
        }
        assert_eq!(std::fs::read(folder.file()).unwrap(), before);
    }

    #[test]
    fn looking_creates_no_file() {
        let folder = Folder::new("look");
        assert!(SignalLog::open_existing(&folder.file()).unwrap().is_none());
        assert!(!folder.file().exists());
        // Such as after a program that was stopped before it wrote the first table.
        std::fs::write(folder.file(), "").unwrap();
        assert!(SignalLog::open_existing(&folder.file()).unwrap().is_none());
        let log = SignalLog::open(&folder.file()).unwrap();
        log.add(&entry("INFY.NS", "2026-03-05", Answer::Hold))
            .unwrap();
        let look = SignalLog::open_existing(&folder.file()).unwrap().unwrap();
        assert_eq!(look.entries().unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let folder = Folder::new("private");
        let path = folder.0.join("new/signals.db");
        SignalLog::open(&path).unwrap();
        let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
    }
}
