//! Saved screens: what a basket file chose from a list on a day, with every symbol of the list, those left out and
//! those that fail later included. Screens are only added. Nothing here changes or deletes one, and the file
//! refuses it too, so that a later look at whether a ranking was any good counts all of them as they were.

use crate::error::EngineError;
use crate::figures::Origin;
use crate::screen::Status;
use chrono::NaiveDate;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, TransactionBehavior, params};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;
use stockwise_types::{Currency, InstrumentId, private_fs};

/// Stored in the file as `PRAGMA user_version`. A file without a table has 0.
const FORMAT: i64 = 1;

/// The number of the format in which a screen is shown to other programs, [`SavedScreen::format`].
pub const SCREEN_FORMAT: u32 = 1;

const SCHEMA: &str = "
CREATE TABLE screens (
    id             INTEGER PRIMARY KEY,
    made_at_ns     INTEGER NOT NULL,
    day            TEXT NOT NULL,
    list           TEXT NOT NULL,
    list_kind      TEXT NOT NULL,
    symbols_hash   TEXT NOT NULL,
    currency       TEXT NOT NULL,
    strategy       TEXT NOT NULL,
    settings       TEXT NOT NULL,
    settings_hash  TEXT NOT NULL,
    version        TEXT NOT NULL,
    amount         TEXT,
    top            INTEGER,
    keep           INTEGER,
    rows           TEXT NOT NULL,
    UNIQUE (settings_hash, list_kind, list, symbols_hash, currency, day)
);
CREATE TRIGGER screens_stay BEFORE UPDATE ON screens
    BEGIN SELECT RAISE(ABORT, 'a saved screen never changes'); END;
CREATE TRIGGER screens_are_kept BEFORE DELETE ON screens
    BEGIN SELECT RAISE(ABORT, 'a saved screen never changes'); END;
PRAGMA user_version = 1;
";

/// Where the symbols of a screen are from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListKind {
    /// A text file, by its name without the folder.
    File,
    /// A group of the settings.
    Group,
    /// Symbols on the command line.
    Symbols,
}

impl ListKind {
    const ALL: [Self; 3] = [Self::File, Self::Group, Self::Symbols];

    /// As it is saved.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Group => "group",
            Self::Symbols => "symbols",
        }
    }
}

/// What is different from the screen before.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    /// It is chosen now and was not.
    New,
    /// It was chosen and is not any more.
    Gone,
}

/// One symbol of a saved screen.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedRow {
    /// The symbol under its canonical name.
    pub symbol: InstrumentId,
    /// `coin`, `index` or `listed`, for a share or a fund.
    pub kind: String,
    pub status: Status,
    /// Its place among those that passed, from 1.
    pub place: Option<usize>,
    /// The value of `rank_by`.
    pub rank: Option<f64>,
    /// Why it has this status, in words.
    pub why: String,
    /// The last finished day, at the exchange of the symbol, and its close. `None` without prices.
    pub day: Option<NaiveDate>,
    pub close: Option<Decimal>,
    /// Whether that close, and those of the symbols that the rule only looks at, were the official ones. `None` without
    /// prices, or when it is not known.
    pub official_close: Option<bool>,
    /// How long it takes to sell [`SavedScreen::amount`].
    pub days_to_sell: Option<f64>,
    /// Where the price is from, such as `yahoo`.
    pub source: String,
    pub change: Option<Change>,
    /// What the rule knew of the company, with the sources.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub figures: Vec<SavedFigure>,
    /// With a score, its place among those that passed in each part, from 0 to 100.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<SavedPart>,
    /// How many ATRs the close is above the 50-day average, from [`crate::extension()`]. `None` when that is not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extension_atr: Option<f64>,
}

/// One part of a score in a saved screen.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedPart {
    /// As the file has it, such as `return(126)`.
    pub name: String,
    pub place: f64,
}

/// One company figure in a saved screen.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedFigure {
    /// As the rules call it, such as `roe`.
    pub name: String,
    pub value: f64,
    #[serde(flatten)]
    pub origin: Origin,
}

/// What a basket file chose from a list on a day.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SavedScreen {
    /// [`SCREEN_FORMAT`].
    pub format: u32,
    /// The newest finished day of its symbols.
    pub day: NaiveDate,
    /// When it was made, after the prices were loaded.
    pub made_at_ns: i64,
    /// The name of the list.
    pub list: String,
    pub list_kind: ListKind,
    /// The one currency of all symbols.
    pub currency: Currency,
    /// The name of the rule, which is not part of what makes it the same rule.
    pub strategy: String,
    /// The settings in effect and their hash, from [`crate::TomlStrategySpec::signal_settings`].
    pub settings: String,
    pub settings_hash: String,
    /// The version of StockWise that made it.
    pub version: String,
    /// The value of a position, by which `days_to_sell` is counted.
    pub amount: Option<Decimal>,
    pub top: Option<usize>,
    pub keep: Option<usize>,
    pub rows: Vec<SavedRow>,
}

impl SavedScreen {
    /// The symbols that the basket would hold.
    #[must_use]
    pub fn held(&self) -> BTreeSet<InstrumentId> {
        let held = self.rows.iter().filter(|row| row.status.is_held());
        held.map(|row| row.symbol.clone()).collect()
    }

    /// Mark what is different from `before`.
    pub fn compare(&mut self, before: &Self) {
        let held = before.held();
        for row in &mut self.rows {
            row.change = match (row.status.is_held(), held.contains(&row.symbol)) {
                (true, false) => Some(Change::New),
                (false, true) => Some(Change::Gone),
                _ => None,
            };
        }
    }

    /// Which symbols it looked at, whatever their order.
    fn symbols_hash(&self) -> String {
        symbols_hash(self.rows.iter().map(|r| &r.symbol))
    }
}

fn symbols_hash<'a>(symbols: impl IntoIterator<Item = &'a InstrumentId>) -> String {
    let names: BTreeSet<String> = symbols.into_iter().map(ToString::to_string).collect();
    let names: Vec<String> = names.into_iter().collect();
    let hash = Sha256::digest(names.join("\n").as_bytes());
    hash.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// What became of a screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KeptAs {
    /// It is saved now.
    New,
    /// The same choice was saved before for this rule, list and day.
    Same,
    /// Another choice was saved before for this rule, list and day, and that one stays.
    Differs,
}

/// The file with the screens.
pub struct ScreenLog {
    conn: Connection,
}

const COLUMNS: &str = "made_at_ns, day, list, list_kind, currency, strategy, settings, settings_hash, version, \
     amount, top, keep, rows";

impl ScreenLog {
    /// Open the file at `path` to add to it. It is created if needed, readable only by its owner.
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

    /// Open the file at `path` to look at it. `None` when nothing was ever saved.
    pub fn open_existing(path: &Path) -> Result<Option<Self>, EngineError> {
        if !path.exists() {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        Ok((format(&conn)? != 0).then_some(Self { conn }))
    }

    /// Save `screen`, unless there is one of the same rule, list, symbols and day.
    pub fn add(&self, screen: &SavedScreen) -> Result<KeptAs, EngineError> {
        let rows = serde_json::to_string(&screen.rows).map_err(|e| unreadable(&e.to_string()))?;
        let (day, symbols) = (screen.day.to_string(), screen.symbols_hash());
        let number = |name, n: Option<usize>| -> Result<Option<i64>, EngineError> {
            n.map(|n| i64::try_from(n).map_err(|_| unreadable(&format!("{name} {n} does not fit"))))
                .transpose()
        };
        let added = self.conn.execute(
            "INSERT INTO screens (made_at_ns, day, list, list_kind, symbols_hash, currency, strategy, settings,
                settings_hash, version, amount, top, keep, rows)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT (settings_hash, list_kind, list, symbols_hash, currency, day) DO NOTHING",
            params![
                screen.made_at_ns,
                day,
                screen.list,
                screen.list_kind.key(),
                symbols,
                screen.currency.code(),
                screen.strategy,
                screen.settings,
                screen.settings_hash,
                screen.version,
                screen.amount.map(|amount| amount.to_string()),
                number("top", screen.top)?,
                number("keep", screen.keep)?,
                rows,
            ],
        )?;
        if added == 1 {
            return Ok(KeptAs::New);
        }
        let first = self.conn.query_row(
            &format!(
                "SELECT {COLUMNS} FROM screens WHERE settings_hash = ?1 AND list_kind = ?2 AND list = ?3
                    AND symbols_hash = ?4 AND currency = ?5 AND day = ?6"
            ),
            params![
                screen.settings_hash,
                screen.list_kind.key(),
                screen.list,
                symbols,
                screen.currency.code(),
                day
            ],
            |row| Ok(read_screen(row)),
        )??;
        Ok(if first.held() == screen.held() {
            KeptAs::Same
        } else {
            KeptAs::Differs
        })
    }

    /// The newest screen of the same rule, list, `symbols` and currency as `screen` from a day before it.
    pub fn before(
        &self,
        screen: &SavedScreen,
        symbols: &[InstrumentId],
    ) -> Result<Option<SavedScreen>, EngineError> {
        let found = self.conn.query_row(
            &format!(
                "SELECT {COLUMNS} FROM screens WHERE settings_hash = ?1 AND list_kind = ?2 AND list = ?3
                    AND symbols_hash = ?4 AND currency = ?5 AND day < ?6 ORDER BY day DESC, id DESC LIMIT 1"
            ),
            params![
                screen.settings_hash,
                screen.list_kind.key(),
                screen.list,
                symbols_hash(symbols),
                screen.currency.code(),
                screen.day.to_string()
            ],
            |row| Ok(read_screen(row)),
        );
        found.optional()?.transpose()
    }

    /// The screen that was saved last.
    pub fn newest(&self) -> Result<Option<SavedScreen>, EngineError> {
        let mut query = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM screens ORDER BY id DESC LIMIT 1"
        ))?;
        let found = query.query_row([], |row| Ok(read_screen(row)));
        found.optional()?.transpose()
    }

    /// All screens, those of the newest day first.
    pub fn screens(&self) -> Result<Vec<SavedScreen>, EngineError> {
        Ok(self
            .screens_with_id()?
            .into_iter()
            .map(|(_, screen)| screen)
            .collect())
    }

    /// All screens with their stable row IDs, those of the newest day first.
    pub fn screens_with_id(&self) -> Result<Vec<(i64, SavedScreen)>, EngineError> {
        let mut query = self.conn.prepare(&format!(
            "SELECT id, {COLUMNS} FROM screens ORDER BY day DESC, id DESC"
        ))?;
        let rows = query.query_map([], |row| {
            let id: i64 = row.get(0)?;
            Ok(read_screen_at(row, 1).map(|screen| (id, screen)))
        })?;
        rows.map(|row| row?).collect()
    }
}

fn read_screen(row: &Row<'_>) -> Result<SavedScreen, EngineError> {
    read_screen_at(row, 0)
}

fn read_screen_at(row: &Row<'_>, offset: usize) -> Result<SavedScreen, EngineError> {
    fn parse<T: std::str::FromStr>(text: &str) -> Result<T, EngineError> {
        text.parse().map_err(|_| unreadable(text))
    }
    let text = |column| row.get::<_, String>(offset + column);
    let number = |name, column| -> Result<Option<usize>, EngineError> {
        let found: Option<i64> = row.get(offset + column)?;
        found
            .map(|n| {
                usize::try_from(n).map_err(|_| unreadable(&format!("{name} {n} is not valid")))
            })
            .transpose()
    };
    let kind = text(3)?;
    let amount: Option<String> = row.get(offset + 9)?;
    let list_kind = ListKind::ALL.into_iter().find(|k| k.key() == kind);
    Ok(SavedScreen {
        format: SCREEN_FORMAT,
        made_at_ns: row.get(offset)?,
        day: parse(&text(1)?)?,
        list: text(2)?,
        list_kind: list_kind.ok_or_else(|| unreadable(&kind))?,
        currency: parse(&text(4)?)?,
        strategy: text(5)?,
        settings: text(6)?,
        settings_hash: text(7)?,
        version: text(8)?,
        amount: amount.as_deref().map(parse).transpose()?,
        top: number("top", 10)?,
        keep: number("keep", 11)?,
        rows: serde_json::from_str(&text(12)?).map_err(|e| unreadable(&e.to_string()))?,
    })
}

/// The format of the file, 0 when it has no table yet.
fn format(conn: &Connection) -> Result<i64, EngineError> {
    let found = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if found > FORMAT {
        return Err(EngineError::NewerScreens {
            found,
            supported: FORMAT,
        });
    }
    Ok(found)
}

fn unreadable(what: &str) -> EngineError {
    EngineError::InvalidParameter {
        name: "saved screen",
        detail: format!("it cannot be read: {what}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use std::path::PathBuf;

    struct Folder(PathBuf);

    impl Folder {
        fn new(tag: &str) -> Self {
            let name = format!("stockwise-screens-{tag}-{}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            let _ = std::fs::remove_dir_all(&dir);
            Self(dir)
        }

        fn file(&self) -> PathBuf {
            self.0.join("data/screens.db")
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn row(symbol: &str, status: Status) -> SavedRow {
        SavedRow {
            symbol: symbol.parse().unwrap(),
            kind: "listed".into(),
            status,
            place: status.passed().then_some(1),
            rank: Some(0.1 + 0.2),
            why: "passed".into(),
            day: Some("2026-03-05".parse().unwrap()),
            close: Some(dec!(1234.5678901234567890)),
            official_close: Some(false),
            days_to_sell: None,
            source: "yahoo".into(),
            change: None,
            figures: Vec::new(),
            parts: Vec::new(),
            extension_atr: Some(1.5),
        }
    }

    fn screen(day: &str, rows: Vec<SavedRow>) -> SavedScreen {
        SavedScreen {
            format: SCREEN_FORMAT,
            day: day.parse().unwrap(),
            made_at_ns: 1_772_712_000_123_456_789,
            list: "my-list.txt".into(),
            list_kind: ListKind::File,
            currency: Currency::INR,
            strategy: "growth".into(),
            settings: "rebalance every=month".into(),
            settings_hash: "abc".into(),
            version: "0.9.0".into(),
            amount: Some(dec!(10000.50)),
            top: Some(10),
            keep: None,
            rows,
        }
    }

    #[test]
    fn a_screen_comes_back_as_it_was_saved_and_the_first_of_a_day_stays() {
        let folder = Folder::new("back");
        assert!(ScreenLog::open_existing(&folder.file()).unwrap().is_none());
        let log = ScreenLog::open(&folder.file()).unwrap();
        let (a, b) = (row("AAA.NS", Status::Chosen), row("BBB.NS", Status::Out));
        let first = screen("2026-03-05", vec![a.clone(), b.clone()]);
        assert_eq!(log.add(&first).unwrap(), KeptAs::New);

        let mut later = screen("2026-03-05", vec![b.clone(), a.clone()]);
        later.made_at_ns += 1;
        assert_eq!(log.add(&later).unwrap(), KeptAs::Same);
        later.rows[0].status = Status::Chosen;
        assert_eq!(log.add(&later).unwrap(), KeptAs::Differs);

        let seen = ScreenLog::open_existing(&folder.file()).unwrap().unwrap();
        assert_eq!(seen.screens().unwrap(), std::slice::from_ref(&first));

        // Another rule, list, currency or set of symbols is another screen.
        let other = |change: fn(&mut SavedScreen)| {
            let mut other = first.clone();
            change(&mut other);
            log.add(&other).unwrap()
        };
        assert_eq!(other(|s| s.settings_hash = "def".into()), KeptAs::New);
        assert_eq!(other(|s| s.list = "other.txt".into()), KeptAs::New);
        assert_eq!(other(|s| s.list_kind = ListKind::Group), KeptAs::New);
        assert_eq!(other(|s| s.currency = Currency::USD), KeptAs::New);
        assert_eq!(other(|s| s.rows.truncate(1)), KeptAs::New);
        assert_eq!(other(|s| s.strategy = "new name".into()), KeptAs::Same);
    }

    #[test]
    fn the_screen_before_says_what_is_new_and_gone() {
        let folder = Folder::new("before");
        let log = ScreenLog::open(&folder.file()).unwrap();
        let rows = |a, b, c| vec![row("AAA.NS", a), row("BBB.NS", b), row("CCC.NS", c)];
        let (held, out) = (Status::Chosen, Status::Out);
        let old = screen("2026-03-02", rows(out, out, out));
        let last = screen("2026-03-05", rows(held, held, out));
        for one in [&last, &old] {
            log.add(one).unwrap();
        }
        let mut now = screen("2026-03-06", rows(Status::Stays, Status::NoAnswer, held));
        let ids = |s: &SavedScreen| -> Vec<InstrumentId> {
            s.rows.iter().map(|r| r.symbol.clone()).collect()
        };
        assert_eq!(log.before(&old, &ids(&old)).unwrap(), None);
        // Not the one of the same day.
        assert_eq!(log.before(&last, &ids(&last)).unwrap(), Some(old));
        let before = log.before(&now, &ids(&now)).unwrap().unwrap();
        now.compare(&before);
        let changes: Vec<Option<Change>> = now.rows.iter().map(|row| row.change).collect();
        assert_eq!(changes, [None, Some(Change::Gone), Some(Change::New)]);
    }

    #[test]
    fn nothing_changes_or_removes_a_screen() {
        let folder = Folder::new("stays");
        let log = ScreenLog::open(&folder.file()).unwrap();
        log.add(&screen("2026-03-05", vec![])).unwrap();
        for sql in ["DELETE FROM screens", "UPDATE screens SET rows = '[]'"] {
            let said = log.conn.execute(sql, []).unwrap_err().to_string();
            assert!(said.contains("never changes"), "{said}");
        }
        log.conn.pragma_update(None, "user_version", 2).unwrap();
        for opened in [
            ScreenLog::open(&folder.file()).err(),
            ScreenLog::open_existing(&folder.file()).err(),
        ] {
            assert!(opened.unwrap().to_string().contains("update stockwise"));
        }
    }

    #[test]
    fn a_status_of_a_newer_version_is_read() {
        let mut saved = serde_json::to_value(row("AAA.NS", Status::Stays)).unwrap();
        assert_eq!(saved["status"], "stays");
        saved["status"] = "of_the_future".into();
        saved["more"] = 5.into();
        let read: SavedRow = serde_json::from_value(saved).unwrap();
        assert_eq!(read.status, Status::NotKnown);
    }

    #[test]
    fn open_existing_is_read_only_and_bad_numbers_are_refused() {
        let folder = Folder::new("readonly-and-bounds");
        let log = ScreenLog::open(&folder.file()).unwrap();
        let valid = screen("2026-03-05", vec![row("AAA.NS", Status::Chosen)]);
        log.add(&valid).unwrap();

        let ro = ScreenLog::open_existing(&folder.file()).unwrap().unwrap();
        let err = ro.add(&screen("2026-03-06", vec![])).unwrap_err();
        assert!(err.to_string().to_lowercase().contains("readonly"), "{err}");

        let mut too_big = screen("2026-03-07", vec![]);
        too_big.top = Some(usize::MAX);
        let err = log.add(&too_big).unwrap_err();
        assert!(err.to_string().contains("does not fit"), "{err}");

        log.conn
            .execute(
                "INSERT INTO screens (made_at_ns, day, list, list_kind, symbols_hash, currency, strategy, settings,
                    settings_hash, version, amount, top, keep, rows)
                 VALUES (1, '2026-03-08', 'my-list.txt', 'file', 'h', 'INR', 'growth', 's', 'abc', '0.9.0', NULL, -1,
                    NULL, '[]')",
                [],
            )
            .unwrap();
        let err = ro.screens().unwrap_err();
        assert!(err.to_string().contains("top -1 is not valid"), "{err}");
    }

    #[test]
    fn before_only_matches_the_same_set_of_symbols() {
        let folder = Folder::new("before-symbols");
        let log = ScreenLog::open(&folder.file()).unwrap();
        let same = screen("2026-03-02", vec![row("AAA.NS", Status::Chosen)]);
        let other = screen("2026-03-05", vec![row("BBB.NS", Status::Chosen)]);
        log.add(&same).unwrap();
        log.add(&other).unwrap();

        let now = screen("2026-03-06", vec![row("AAA.NS", Status::Chosen)]);
        let only = |sym: &str| vec![sym.parse().unwrap()];
        assert_eq!(
            log.before(&now, &only("AAA.NS")).unwrap(),
            Some(same.clone())
        );
        // Empty rows still find the right prior screen when symbols are passed explicitly.
        let mut empty_now = now.clone();
        empty_now.rows.clear();
        assert_eq!(log.before(&empty_now, &only("AAA.NS")).unwrap(), Some(same));
        let unseen = screen("2026-03-06", vec![row("CCC.NS", Status::Chosen)]);
        assert_eq!(log.before(&unseen, &only("CCC.NS")).unwrap(), None);
    }
}
