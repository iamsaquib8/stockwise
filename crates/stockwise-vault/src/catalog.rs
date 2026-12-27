//! SQLite WAL catalog indexing instruments and `.swv` segment metadata.

use crate::{SegmentKind, VaultError};
use rusqlite::{Connection, ErrorCode, OptionalExtension, Row, TransactionBehavior, params};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::sync::Mutex;
use stockwise_types::{Dividend, InstrumentId, private_fs};

/// Newest layout of the tables that this version knows, kept in the file as `PRAGMA user_version`.
/// Catalogs from before it was kept have 0 and the same tables as 1. Raise it only for a change that
/// an older version would misread, because an older version refuses the file then. A new format of the
/// `.swv` files is such a change: an older version then stops before it takes in new prices or looks
/// for damaged files.
const SCHEMA_VERSION: i64 = 1;

const SETTINGS_SQL: &str = "
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;
";

const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS instruments (
    venue TEXT NOT NULL,
    symbol TEXT NOT NULL,
    price_scale INTEGER NOT NULL,
    qty_scale INTEGER NOT NULL,
    PRIMARY KEY (venue, symbol)
);

CREATE TABLE IF NOT EXISTS segments (
    venue TEXT NOT NULL,
    symbol TEXT NOT NULL,
    kind TEXT NOT NULL,
    period TEXT NOT NULL,
    rel_path TEXT NOT NULL,
    price_scale INTEGER NOT NULL,
    qty_scale INTEGER NOT NULL,
    record_count INTEGER NOT NULL,
    min_ts_ns INTEGER NOT NULL,
    max_ts_ns INTEGER NOT NULL,
    crc32 INTEGER NOT NULL,
    byte_len INTEGER NOT NULL,
    updated_at_ns INTEGER NOT NULL,
    PRIMARY KEY (venue, symbol, kind, period),
    FOREIGN KEY (venue, symbol) REFERENCES instruments (venue, symbol) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_segments_lookup
    ON segments (venue, symbol, kind, min_ts_ns, max_ts_ns);

CREATE TABLE IF NOT EXISTS coverage (
    venue TEXT NOT NULL,
    symbol TEXT NOT NULL,
    kind TEXT NOT NULL,
    from_ns INTEGER NOT NULL,
    to_ns INTEGER NOT NULL,
    PRIMARY KEY (venue, symbol, kind, from_ns)
);

CREATE TABLE IF NOT EXISTS merged_names (
    venue TEXT NOT NULL,
    symbol TEXT NOT NULL,
    kind TEXT NOT NULL,
    PRIMARY KEY (venue, symbol, kind)
);

CREATE TABLE IF NOT EXISTS dividends (
    venue TEXT NOT NULL,
    symbol TEXT NOT NULL,
    kind TEXT NOT NULL,
    ex_ns INTEGER NOT NULL,
    amount TEXT NOT NULL,
    PRIMARY KEY (venue, symbol, kind, ex_ns)
);

CREATE TABLE IF NOT EXISTS listings (
    venue TEXT NOT NULL,
    symbol TEXT NOT NULL,
    unit TEXT NOT NULL,
    PRIMARY KEY (venue, symbol)
);
";

fn schema_version(conn: &Connection) -> Result<i64, VaultError> {
    let found = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(|err| sqlite_err("read catalog version".to_string(), err))?;
    if found > SCHEMA_VERSION {
        return Err(VaultError::NewerCatalog {
            found,
            supported: SCHEMA_VERSION,
        });
    }
    Ok(found)
}

/// Catalog metadata describing a single `.swv` segment file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentMeta {
    /// Canonical instrument identifier (`VENUE:SYMBOL`).
    pub instrument: InstrumentId,
    /// Segment payload layout kind.
    pub kind: SegmentKind,
    /// UTC monthly partition key (`YYYY-MM`).
    pub period: String,
    /// Vault-relative POSIX path to the `.swv` file.
    pub rel_path: String,
    /// Fixed decimal scale for integer price mantissas (`0..=28`).
    pub price_scale: u8,
    /// Fixed decimal scale for integer quantity mantissas (`0..=28`).
    pub qty_scale: u8,
    /// Number of fixed-width records in this segment.
    pub record_count: u64,
    /// Minimum timestamp (UTC ns) covered by this segment.
    pub min_ts_ns: i64,
    /// Maximum timestamp (UTC ns) covered by this segment.
    pub max_ts_ns: i64,
    /// IEEE CRC-32 checksum over the segment payload bytes.
    pub crc32: u32,
    /// Total file size in bytes (header + payload).
    pub byte_len: u64,
    /// Last catalog update timestamp in UTC nanoseconds.
    pub updated_at_ns: i64,
}

/// Thread-safe handle to the SQLite WAL vault catalog (`catalog.db`).
#[derive(Debug)]
pub struct Catalog {
    conn: Mutex<Connection>,
}

impl Catalog {
    /// Open (or create) the SQLite WAL catalog at `path` and initialize its schema.
    pub fn open(path: &Path) -> Result<Self, VaultError> {
        Self::open_with_root(path, None)
    }

    /// Open (or create) the SQLite WAL catalog at `path`, optionally providing the vault root
    /// so legacy migrations can recover exact per-segment `(price_scale, qty_scale)` values from
    /// each `.swv` file's 32-byte `SWV1` header.
    pub fn open_with_root(path: &Path, vault_root: Option<&Path>) -> Result<Self, VaultError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            private_fs::create_dir_all(parent).map_err(|err| VaultError::Io {
                context: format!("create catalog dir {}", parent.display()),
                message: err.to_string(),
            })?;
        }
        private_fs::prepare_sqlite(path);
        let conn = Connection::open(path)
            .map_err(|err| sqlite_err(format!("open catalog {}", path.display()), err))?;
        Self::init(conn, vault_root)
    }

    /// Open an isolated in-memory SQLite catalog (primarily for tests).
    pub fn open_in_memory() -> Result<Self, VaultError> {
        let conn = Connection::open_in_memory()
            .map_err(|err| sqlite_err("open in-memory catalog".to_string(), err))?;
        Self::init(conn, None)
    }

    fn init(mut conn: Connection, vault_root: Option<&Path>) -> Result<Self, VaultError> {
        // Before anything is changed in it.
        schema_version(&conn)?;
        let busy = |err: &rusqlite::Error| err.sqlite_error_code() == Some(ErrorCode::DatabaseBusy);
        private_fs::set_up_sqlite(busy, || conn.execute_batch(SETTINGS_SQL))
            .map_err(|err| sqlite_err("set up catalog".to_string(), err))?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| sqlite_err("begin catalog transaction".to_string(), err))?;
        // Again, now that no other program can convert it: a newer one may just have.
        let found = schema_version(&tx)?;
        tx.execute_batch(SCHEMA_SQL)
            .map_err(|err| sqlite_err("initialize catalog schema".to_string(), err))?;
        Self::migrate_segment_scales(&tx, vault_root)?;
        if found < SCHEMA_VERSION {
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)
                .map_err(|err| sqlite_err("write catalog version".to_string(), err))?;
        }
        tx.commit()
            .map_err(|err| sqlite_err("commit catalog transaction".to_string(), err))?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn migrate_segment_scales(
        tx: &Connection,
        vault_root: Option<&Path>,
    ) -> Result<(), VaultError> {
        let columns: Vec<String> = {
            let mut stmt = tx
                .prepare("PRAGMA table_info(segments)")
                .map_err(|err| sqlite_err("inspect segments schema".to_string(), err))?;
            stmt.query_map([], |row| row.get::<_, String>(1))
                .map_err(|err| sqlite_err("query segments columns".to_string(), err))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|err| sqlite_err("read segments column name".to_string(), err))?
        };

        let has_price = columns.iter().any(|c| c == "price_scale");
        let has_qty = columns.iter().any(|c| c == "qty_scale");
        if has_price && has_qty {
            return Ok(());
        }

        if !has_price {
            tx.execute_batch(
                "ALTER TABLE segments ADD COLUMN price_scale INTEGER NOT NULL DEFAULT 0;",
            )
            .map_err(|err| sqlite_err("add segments.price_scale column".to_string(), err))?;
            tx.execute_batch(
                "UPDATE segments
                 SET price_scale = COALESCE(
                         (SELECT i.price_scale FROM instruments i
                          WHERE i.venue = segments.venue AND i.symbol = segments.symbol),
                         price_scale
                     );",
            )
            .map_err(|err| sqlite_err("backfill segments.price_scale".to_string(), err))?;
        }
        if !has_qty {
            tx.execute_batch(
                "ALTER TABLE segments ADD COLUMN qty_scale INTEGER NOT NULL DEFAULT 0;",
            )
            .map_err(|err| sqlite_err("add segments.qty_scale column".to_string(), err))?;
            tx.execute_batch(
                "UPDATE segments
                 SET qty_scale = COALESCE(
                         (SELECT i.qty_scale FROM instruments i
                          WHERE i.venue = segments.venue AND i.symbol = segments.symbol),
                         qty_scale
                     );",
            )
            .map_err(|err| sqlite_err("backfill segments.qty_scale".to_string(), err))?;
        }

        if let Some(root) = vault_root {
            let legacy_rows: Vec<(String, String, String, String, String)> = {
                let mut stmt = tx
                    .prepare("SELECT venue, symbol, kind, period, rel_path FROM segments")
                    .map_err(|err| {
                        sqlite_err("prepare legacy segments header scan".to_string(), err)
                    })?;
                stmt.query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                })
                .map_err(|err| {
                    sqlite_err("query legacy segments for header scan".to_string(), err)
                })?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|err| {
                    sqlite_err("read legacy segment row for header scan".to_string(), err)
                })?
            };

            for (venue, symbol, kind, period, rel_path) in legacy_rows {
                if let Some((hdr_price_scale, hdr_qty_scale)) =
                    read_segment_header_scales(root, &rel_path, &kind)
                {
                    if !has_price {
                        tx.execute(
                            "UPDATE segments SET price_scale = ?1
                             WHERE venue = ?2 AND symbol = ?3 AND kind = ?4 AND period = ?5",
                            params![i64::from(hdr_price_scale), venue, symbol, kind, period],
                        )
                        .map_err(|err| {
                            sqlite_err(
                                "backfill segment price_scale from SWV1 header".to_string(),
                                err,
                            )
                        })?;
                    }
                    if !has_qty {
                        tx.execute(
                            "UPDATE segments SET qty_scale = ?1
                             WHERE venue = ?2 AND symbol = ?3 AND kind = ?4 AND period = ?5",
                            params![i64::from(hdr_qty_scale), venue, symbol, kind, period],
                        )
                        .map_err(|err| {
                            sqlite_err(
                                "backfill segment qty_scale from SWV1 header".to_string(),
                                err,
                            )
                        })?;
                    }
                }
            }
        }

        Ok(())
    }

    pub(crate) fn lock_conn(&self) -> Result<std::sync::MutexGuard<'_, Connection>, VaultError> {
        self.conn.lock().map_err(|_| VaultError::Sqlite {
            context: "lock catalog connection".to_string(),
            message: "mutex poisoned".to_string(),
        })
    }

    /// Return the active SQLite `journal_mode` pragma value (e.g. `"wal"` or `"memory"`).
    pub fn journal_mode(&self) -> Result<String, VaultError> {
        let conn = self.lock_conn()?;
        conn.query_row("PRAGMA journal_mode;", [], |row| row.get(0))
            .map_err(|err| sqlite_err("query journal_mode".to_string(), err))
    }

    /// Time ranges already downloaded for a series, ascending and disjoint.
    pub fn coverage(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
    ) -> Result<Vec<(i64, i64)>, VaultError> {
        let conn = self.lock_conn()?;
        query_coverage(&conn, instrument, kind.as_str())
            .map_err(|err| sqlite_err("read coverage".to_string(), err))
    }

    /// Record `[from_ns, to_ns]` as downloaded, merging ranges that overlap or touch.
    pub fn add_coverage(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<(), VaultError> {
        let mut conn = self.lock_conn()?;
        let fail = |err| sqlite_err("write coverage".to_string(), err);
        let tx = conn.transaction().map_err(fail)?;
        extend_coverage(&tx, instrument, kind.as_str(), (from_ns, to_ns)).map_err(fail)?;
        tx.commit().map_err(fail)
    }

    /// Take `[from_ns, to_ns]` out of what counts as downloaded.
    pub(crate) fn cut_coverage(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
        range: (i64, i64),
    ) -> Result<(), VaultError> {
        let mut conn = self.lock_conn()?;
        let fail = |err| sqlite_err("cut coverage".to_string(), err);
        let tx = conn.transaction().map_err(fail)?;
        cut_coverage(&tx, instrument, kind.as_str(), range).map_err(fail)?;
        tx.commit().map_err(fail)
    }

    /// Forget one month of a series and that it was downloaded.
    pub(crate) fn forget_month(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
        period: &str,
        range: (i64, i64),
    ) -> Result<(), VaultError> {
        let mut conn = self.lock_conn()?;
        let fail = |err| sqlite_err("forget a month".to_string(), err);
        let tx = conn.transaction().map_err(fail)?;
        tx.execute(
            "DELETE FROM segments WHERE venue = ?1 AND symbol = ?2 AND kind = ?3 AND period = ?4",
            params![
                instrument.venue(),
                instrument.symbol(),
                kind.as_str(),
                period
            ],
        )
        .map_err(fail)?;
        cut_coverage(&tx, instrument, kind.as_str(), range).map_err(fail)?;
        tx.commit().map_err(fail)
    }

    /// Time ranges whose dividends are known, ascending and disjoint.
    pub fn dividend_coverage(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
    ) -> Result<Vec<(i64, i64)>, VaultError> {
        let conn = self.lock_conn()?;
        query_coverage(&conn, instrument, &dividend_kind(kind))
            .map_err(|err| sqlite_err("read dividend coverage".to_string(), err))
    }

    /// Replace the dividends with an ex-date in the inclusive range `asked`, and record `known` as
    /// covered. They belong to one bar series, as their amounts are in its split adjustment.
    pub fn replace_dividends(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
        asked: (i64, i64),
        dividends: &[Dividend],
        known: (i64, i64),
    ) -> Result<(), VaultError> {
        // A regular and a special dividend can share an ex-date.
        let mut per_date: BTreeMap<i64, Decimal> = BTreeMap::new();
        for dividend in dividends {
            let sum = per_date.entry(dividend.ex_ns).or_default();
            *sum = sum
                .checked_add(dividend.amount)
                .filter(|_| dividend.amount > Decimal::ZERO && dividend.instrument == *instrument)
                .ok_or_else(|| VaultError::InvalidRecord {
                    reason: format!("dividend of {} for {instrument}", dividend.amount),
                })?;
        }
        let mut conn = self.lock_conn()?;
        let fail = |err| sqlite_err("write dividends".to_string(), err);
        let tx = conn.transaction().map_err(fail)?;
        let (venue, symbol, kind_name) = (instrument.venue(), instrument.symbol(), kind.as_str());
        tx.execute(
            "DELETE FROM dividends WHERE venue = ?1 AND symbol = ?2 AND kind = ?3 AND ex_ns BETWEEN ?4 AND ?5",
            params![venue, symbol, kind_name, asked.0, asked.1],
        )
        .map_err(fail)?;
        for (ex_ns, amount) in per_date {
            tx.execute(
                "INSERT OR REPLACE INTO dividends (venue, symbol, kind, ex_ns, amount) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![venue, symbol, kind_name, ex_ns, amount.to_string()],
            )
            .map_err(fail)?;
        }
        extend_coverage(&tx, instrument, &dividend_kind(kind), known).map_err(fail)?;
        tx.commit().map_err(fail)
    }

    /// Saved dividends with an ex-date in `[from_ns, to_ns]`, oldest first.
    pub fn dividends(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<Vec<Dividend>, VaultError> {
        let conn = self.lock_conn()?;
        let fail = |err| sqlite_err("read dividends".to_string(), err);
        let mut stmt = conn
            .prepare(
                "SELECT ex_ns, amount FROM dividends WHERE venue = ?1 AND symbol = ?2 AND kind = ?3 AND ex_ns BETWEEN ?4 AND ?5 ORDER BY ex_ns",
            )
            .map_err(fail)?;
        let rows: Vec<(i64, String)> = stmt
            .query_map(
                params![
                    instrument.venue(),
                    instrument.symbol(),
                    kind.as_str(),
                    from_ns,
                    to_ns
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(fail)?
            .collect::<Result<_, _>>()
            .map_err(fail)?;
        rows.into_iter()
            .map(|(ex_ns, amount)| {
                Ok(Dividend {
                    instrument: instrument.clone(),
                    ex_ns,
                    amount: amount.parse().map_err(|_| VaultError::InvalidRecord {
                        reason: format!("saved dividend `{amount}` for {instrument}"),
                    })?,
                })
            })
            .collect()
    }

    /// Forget a series: its coverage ranges, dividends and segment rows.
    pub fn delete_series(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
    ) -> Result<(), VaultError> {
        let conn = self.lock_conn()?;
        delete_series(&conn, instrument, kind)
    }

    /// Put `metas` in the place of everything known about a series, with the changes of `also`, all or
    /// nothing.
    pub(crate) fn replace_series(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
        metas: &[SegmentMeta],
        also: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<(), VaultError>,
    ) -> Result<(), VaultError> {
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction()
            .map_err(|err| sqlite_err("begin replacing a series".to_string(), err))?;
        delete_series(&tx, instrument, kind)?;
        for meta in metas {
            Self::upsert_in(&tx, meta)?;
        }
        also(&tx)?;
        tx.commit()
            .map_err(|err| sqlite_err("commit replacing a series".to_string(), err))
    }

    /// Forget everything about a listing, also what it is quoted in, all or nothing.
    pub(crate) fn forget_listing(&self, instrument: &InstrumentId) -> Result<(), VaultError> {
        let mut conn = self.lock_conn()?;
        let fail = |err| sqlite_err("forget a listing".to_string(), err);
        let tx = conn.transaction().map_err(fail)?;
        for table in ["coverage", "dividends", "segments", "listings"] {
            tx.execute(
                &format!("DELETE FROM {table} WHERE venue = ?1 AND symbol = ?2"),
                params![instrument.venue(), instrument.symbol()],
            )
            .map_err(fail)?;
        }
        tx.commit().map_err(fail)
    }

    /// Series saved under a name that is not the listing's canonical one, longest first, which
    /// [`Self::set_merged`] has not been called for.
    pub(crate) fn unmerged_names(&self) -> Result<Vec<(InstrumentId, SegmentKind)>, VaultError> {
        let conn = self.lock_conn()?;
        let fail = |err| sqlite_err("list names".to_string(), err);
        let mut stmt = conn
            .prepare(
                "SELECT venue, symbol, kind FROM segments
                 WHERE venue <> 'AUTO' AND venue NOT LIKE '%-RAW'
                   AND NOT EXISTS (SELECT 1 FROM merged_names m WHERE m.venue = segments.venue
                       AND m.symbol = segments.symbol AND m.kind = segments.kind)
                 GROUP BY venue, symbol, kind ORDER BY SUM(record_count) DESC",
            )
            .map_err(fail)?;
        let rows: Vec<(String, String, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .map_err(fail)?
            .collect::<Result<_, _>>()
            .map_err(fail)?;
        let mut found = Vec::new();
        for (venue, symbol, kind) in rows {
            let id = InstrumentId::try_new(&venue, &symbol)?;
            if !id.is_canonical() {
                found.push((id, kind.parse()?));
            }
        }
        Ok(found)
    }

    /// Note that a series saved under another name has been dealt with.
    pub(crate) fn set_merged(
        &self,
        name: &InstrumentId,
        kind: SegmentKind,
    ) -> Result<(), VaultError> {
        self.lock_conn()?
            .execute(
                "INSERT OR IGNORE INTO merged_names (venue, symbol, kind) VALUES (?1, ?2, ?3)",
                params![name.venue(), name.symbol(), kind.as_str()],
            )
            .map(|_| ())
            .map_err(|err| sqlite_err("note merged name".to_string(), err))
    }

    /// Look up the stored `(price_scale, qty_scale)` for an instrument, if registered.
    pub fn get_instrument_scales(
        &self,
        instrument: &InstrumentId,
    ) -> Result<Option<(u8, u8)>, VaultError> {
        let conn = self.lock_conn()?;
        let row: Option<(i64, i64)> = conn
            .query_row(
                "SELECT price_scale, qty_scale FROM instruments WHERE venue = ?1 AND symbol = ?2",
                params![instrument.venue(), instrument.symbol()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|err| sqlite_err("get_instrument_scales".to_string(), err))?;
        match row {
            Some((ps, qs)) => Ok(Some((
                parse_scale(ps, "price_scale")?,
                parse_scale(qs, "qty_scale")?,
            ))),
            None => Ok(None),
        }
    }

    /// Atomically upsert an instrument and its segment metadata row.
    pub fn upsert_segment(&self, meta: &SegmentMeta) -> Result<(), VaultError> {
        self.upsert_segments([meta])
    }

    /// Upsert many segments, all or none.
    pub fn upsert_segments<'a>(
        &self,
        metas: impl IntoIterator<Item = &'a SegmentMeta>,
    ) -> Result<(), VaultError> {
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction()
            .map_err(|err| sqlite_err("begin upsert transaction".to_string(), err))?;
        for meta in metas {
            Self::upsert_in(&tx, meta)?;
        }
        tx.commit()
            .map_err(|err| sqlite_err("commit upsert transaction".to_string(), err))
    }

    fn upsert_in(tx: &rusqlite::Transaction<'_>, meta: &SegmentMeta) -> Result<(), VaultError> {
        if meta.price_scale > 28 {
            return Err(VaultError::InvalidScale {
                field: "price_scale",
                scale: meta.price_scale,
            });
        }
        if meta.qty_scale > 28 {
            return Err(VaultError::InvalidScale {
                field: "qty_scale",
                scale: meta.qty_scale,
            });
        }
        if meta.record_count > 0 && meta.min_ts_ns > meta.max_ts_ns {
            return Err(VaultError::InvalidRecord {
                reason: format!(
                    "segment min_ts_ns {} exceeds max_ts_ns {}",
                    meta.min_ts_ns, meta.max_ts_ns
                ),
            });
        }
        let record_count =
            i64::try_from(meta.record_count).map_err(|_| VaultError::InvalidRecord {
                reason: format!("record_count {} exceeds SQLite i64::MAX", meta.record_count),
            })?;
        let byte_len = i64::try_from(meta.byte_len).map_err(|_| VaultError::InvalidRecord {
            reason: format!("byte_len {} exceeds SQLite i64::MAX", meta.byte_len),
        })?;
        let crc_i64 = i64::from(meta.crc32);

        tx.execute(
            "INSERT INTO instruments (venue, symbol, price_scale, qty_scale)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (venue, symbol) DO UPDATE SET
                 price_scale = excluded.price_scale,
                 qty_scale = excluded.qty_scale",
            params![
                meta.instrument.venue(),
                meta.instrument.symbol(),
                i64::from(meta.price_scale),
                i64::from(meta.qty_scale),
            ],
        )
        .map_err(|err| sqlite_err("upsert instrument".to_string(), err))?;

        tx.execute(
            "INSERT INTO segments (
                 venue, symbol, kind, period, rel_path, price_scale, qty_scale,
                 record_count, min_ts_ns, max_ts_ns, crc32, byte_len, updated_at_ns
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT (venue, symbol, kind, period) DO UPDATE SET
                 rel_path = excluded.rel_path,
                 price_scale = excluded.price_scale,
                 qty_scale = excluded.qty_scale,
                 record_count = excluded.record_count,
                 min_ts_ns = excluded.min_ts_ns,
                 max_ts_ns = excluded.max_ts_ns,
                 crc32 = excluded.crc32,
                 byte_len = excluded.byte_len,
                 updated_at_ns = excluded.updated_at_ns",
            params![
                meta.instrument.venue(),
                meta.instrument.symbol(),
                meta.kind.as_str(),
                meta.period,
                meta.rel_path,
                i64::from(meta.price_scale),
                i64::from(meta.qty_scale),
                record_count,
                meta.min_ts_ns,
                meta.max_ts_ns,
                crc_i64,
                byte_len,
                meta.updated_at_ns,
            ],
        )
        .map_err(|err| sqlite_err("upsert segment".to_string(), err))?;
        Ok(())
    }

    /// Look up a single cataloged segment by its primary key `(instrument, kind, period)`.
    pub fn get_segment(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
        period: &str,
    ) -> Result<Option<SegmentMeta>, VaultError> {
        let conn = self.lock_conn()?;
        let row = conn
            .query_row(
                "SELECT s.venue, s.symbol, s.kind, s.period, s.rel_path,
                        s.price_scale, s.qty_scale, s.record_count,
                        s.min_ts_ns, s.max_ts_ns, s.crc32, s.byte_len, s.updated_at_ns
                 FROM segments s
                 WHERE s.venue = ?1 AND s.symbol = ?2 AND s.kind = ?3 AND s.period = ?4",
                params![
                    instrument.venue(),
                    instrument.symbol(),
                    kind.as_str(),
                    period
                ],
                read_raw_segment_row,
            )
            .optional()
            .map_err(|err| sqlite_err("get_segment".to_string(), err))?;
        row.map(row_to_meta).transpose()
    }

    /// Return `true` if any catalog row other than `(instrument, kind, period)` references
    /// `rel_path`.
    pub fn is_rel_path_shared(
        &self,
        rel_path: &str,
        instrument: &InstrumentId,
        kind: SegmentKind,
        period: &str,
    ) -> Result<bool, VaultError> {
        let conn = self.lock_conn()?;
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM segments
                 WHERE rel_path = ?1
                   AND NOT (venue = ?2 AND symbol = ?3 AND kind = ?4 AND period = ?5)",
                params![
                    rel_path,
                    instrument.venue(),
                    instrument.symbol(),
                    kind.as_str(),
                    period
                ],
                |row| row.get(0),
            )
            .map_err(|err| sqlite_err("is_rel_path_shared".to_string(), err))?;
        Ok(count > 0)
    }

    /// List all cataloged segments, optionally filtered to a single [`InstrumentId`].
    pub fn list_segments(
        &self,
        symbol_filter: Option<&InstrumentId>,
    ) -> Result<Vec<SegmentMeta>, VaultError> {
        let conn = self.lock_conn()?;
        let mut results = Vec::new();
        match symbol_filter {
            Some(id) => {
                let mut stmt = conn
                    .prepare(
                        "SELECT s.venue, s.symbol, s.kind, s.period, s.rel_path,
                                s.price_scale, s.qty_scale, s.record_count,
                                s.min_ts_ns, s.max_ts_ns, s.crc32, s.byte_len, s.updated_at_ns
                         FROM segments s
                         WHERE s.venue = ?1 AND s.symbol = ?2
                         ORDER BY s.venue, s.symbol, s.kind, s.period",
                    )
                    .map_err(|err| sqlite_err("prepare list_segments filtered".to_string(), err))?;
                let rows = stmt
                    .query_map(params![id.venue(), id.symbol()], read_raw_segment_row)
                    .map_err(|err| sqlite_err("query list_segments filtered".to_string(), err))?;
                for row in rows {
                    results.push(row_to_meta(
                        row.map_err(|err| sqlite_err("read segment row".to_string(), err))?,
                    )?);
                }
            }
            None => {
                let mut stmt = conn
                    .prepare(
                        "SELECT s.venue, s.symbol, s.kind, s.period, s.rel_path,
                                s.price_scale, s.qty_scale, s.record_count,
                                s.min_ts_ns, s.max_ts_ns, s.crc32, s.byte_len, s.updated_at_ns
                         FROM segments s
                         ORDER BY s.venue, s.symbol, s.kind, s.period",
                    )
                    .map_err(|err| sqlite_err("prepare list_segments".to_string(), err))?;
                let rows = stmt
                    .query_map([], read_raw_segment_row)
                    .map_err(|err| sqlite_err("query list_segments".to_string(), err))?;
                for row in rows {
                    results.push(row_to_meta(
                        row.map_err(|err| sqlite_err("read segment row".to_string(), err))?,
                    )?);
                }
            }
        }
        Ok(results)
    }

    /// Find segments for `instrument` and `kind` whose `[min_ts_ns, max_ts_ns]` overlaps
    /// `[from_ts_ns, to_ts_ns]`.
    pub fn find_segments(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
        from_ts_ns: i64,
        to_ts_ns: i64,
    ) -> Result<Vec<SegmentMeta>, VaultError> {
        if from_ts_ns > to_ts_ns {
            return Ok(Vec::new());
        }
        let conn = self.lock_conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT s.venue, s.symbol, s.kind, s.period, s.rel_path,
                        s.price_scale, s.qty_scale, s.record_count,
                        s.min_ts_ns, s.max_ts_ns, s.crc32, s.byte_len, s.updated_at_ns
                 FROM segments s
                 WHERE s.venue = ?1
                   AND s.symbol = ?2
                   AND s.kind = ?3
                   AND s.max_ts_ns >= ?4
                   AND s.min_ts_ns <= ?5
                 ORDER BY s.period, s.min_ts_ns",
            )
            .map_err(|err| sqlite_err("prepare find_segments".to_string(), err))?;
        let rows = stmt
            .query_map(
                params![
                    instrument.venue(),
                    instrument.symbol(),
                    kind.as_str(),
                    from_ts_ns,
                    to_ts_ns
                ],
                read_raw_segment_row,
            )
            .map_err(|err| sqlite_err("query find_segments".to_string(), err))?;
        let mut results = Vec::new();
        for row in rows {
            results.push(row_to_meta(
                row.map_err(|err| sqlite_err("read segment row".to_string(), err))?,
            )?);
        }
        Ok(results)
    }
}

struct RawSegmentRow {
    venue: String,
    symbol: String,
    kind: String,
    period: String,
    rel_path: String,
    price_scale: i64,
    qty_scale: i64,
    record_count: i64,
    min_ts_ns: i64,
    max_ts_ns: i64,
    crc32: i64,
    byte_len: i64,
    updated_at_ns: i64,
}

fn delete_series(
    conn: &Connection,
    instrument: &InstrumentId,
    kind: SegmentKind,
) -> Result<(), VaultError> {
    let dividend_coverage = dividend_kind(kind);
    for (table, kind) in [
        ("coverage", kind.as_str()),
        ("coverage", dividend_coverage.as_str()),
        ("dividends", kind.as_str()),
        ("segments", kind.as_str()),
    ] {
        conn.execute(
            &format!("DELETE FROM {table} WHERE venue = ?1 AND symbol = ?2 AND kind = ?3"),
            params![instrument.venue(), instrument.symbol(), kind],
        )
        .map_err(|err| sqlite_err("delete series".to_string(), err))?;
    }
    Ok(())
}

/// Name of a series' dividends in the `coverage` table.
fn dividend_kind(kind: SegmentKind) -> String {
    format!("{}:dividends", kind.as_str())
}

fn extend_coverage(
    conn: &Connection,
    instrument: &InstrumentId,
    kind: &str,
    range: (i64, i64),
) -> rusqlite::Result<()> {
    if range.0 > range.1 {
        return Ok(());
    }
    let mut ranges = query_coverage(conn, instrument, kind)?;
    ranges.push(range);
    ranges.sort_unstable();
    let mut merged: Vec<(i64, i64)> = Vec::with_capacity(ranges.len());
    for (from, to) in ranges {
        match merged.last_mut() {
            Some(last) if from <= last.1.saturating_add(1) => last.1 = last.1.max(to),
            _ => merged.push((from, to)),
        }
    }
    store_coverage(conn, instrument, kind, &merged)
}

fn cut_coverage(
    conn: &Connection,
    instrument: &InstrumentId,
    kind: &str,
    (cut_from, cut_to): (i64, i64),
) -> rusqlite::Result<()> {
    let mut left = Vec::new();
    for (from, to) in query_coverage(conn, instrument, kind)? {
        if from < cut_from {
            left.push((from, to.min(cut_from - 1)));
        }
        if to > cut_to {
            left.push((from.max(cut_to + 1), to));
        }
    }
    store_coverage(conn, instrument, kind, &left)
}

fn store_coverage(
    conn: &Connection,
    instrument: &InstrumentId,
    kind: &str,
    ranges: &[(i64, i64)],
) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM coverage WHERE venue = ?1 AND symbol = ?2 AND kind = ?3",
        params![instrument.venue(), instrument.symbol(), kind],
    )?;
    for (from, to) in ranges {
        conn.execute(
            "INSERT INTO coverage (venue, symbol, kind, from_ns, to_ns) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![instrument.venue(), instrument.symbol(), kind, from, to],
        )?;
    }
    Ok(())
}

fn query_coverage(
    conn: &Connection,
    instrument: &InstrumentId,
    kind: &str,
) -> rusqlite::Result<Vec<(i64, i64)>> {
    let mut stmt = conn.prepare(
        "SELECT from_ns, to_ns FROM coverage WHERE venue = ?1 AND symbol = ?2 AND kind = ?3 ORDER BY from_ns",
    )?;
    stmt.query_map(
        params![instrument.venue(), instrument.symbol(), kind],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?
    .collect()
}

fn read_raw_segment_row(row: &Row<'_>) -> rusqlite::Result<RawSegmentRow> {
    Ok(RawSegmentRow {
        venue: row.get(0)?,
        symbol: row.get(1)?,
        kind: row.get(2)?,
        period: row.get(3)?,
        rel_path: row.get(4)?,
        price_scale: row.get(5)?,
        qty_scale: row.get(6)?,
        record_count: row.get(7)?,
        min_ts_ns: row.get(8)?,
        max_ts_ns: row.get(9)?,
        crc32: row.get(10)?,
        byte_len: row.get(11)?,
        updated_at_ns: row.get(12)?,
    })
}

fn row_to_meta(raw: RawSegmentRow) -> Result<SegmentMeta, VaultError> {
    let instrument = InstrumentId::try_new(&raw.venue, &raw.symbol)?;
    let kind: SegmentKind = raw.kind.parse()?;
    let price_scale = parse_scale(raw.price_scale, "price_scale")?;
    let qty_scale = parse_scale(raw.qty_scale, "qty_scale")?;
    let record_count = u64::try_from(raw.record_count).map_err(|_| VaultError::InvalidRecord {
        reason: format!("negative record_count in catalog: {}", raw.record_count),
    })?;
    let crc32 = u32::try_from(raw.crc32).map_err(|_| VaultError::InvalidRecord {
        reason: format!("out-of-range crc32 in catalog: {}", raw.crc32),
    })?;
    let byte_len = u64::try_from(raw.byte_len).map_err(|_| VaultError::InvalidRecord {
        reason: format!("negative byte_len in catalog: {}", raw.byte_len),
    })?;
    Ok(SegmentMeta {
        instrument,
        kind,
        period: raw.period,
        rel_path: raw.rel_path,
        price_scale,
        qty_scale,
        record_count,
        min_ts_ns: raw.min_ts_ns,
        max_ts_ns: raw.max_ts_ns,
        crc32,
        byte_len,
        updated_at_ns: raw.updated_at_ns,
    })
}

fn parse_scale(raw: i64, field: &'static str) -> Result<u8, VaultError> {
    let s = u8::try_from(raw).map_err(|_| VaultError::InvalidScale {
        field,
        scale: u8::MAX,
    })?;
    if s > 28 {
        return Err(VaultError::InvalidScale { field, scale: s });
    }
    Ok(s)
}

fn read_segment_header_scales(
    root: &Path,
    rel_path: &str,
    expected_kind: &str,
) -> Option<(u8, u8)> {
    let abs_path = crate::vault::resolve_segment_path(root, rel_path).ok()?;
    private_fs::tighten(&abs_path);
    let mut file = std::fs::File::open(abs_path).ok()?;
    let mut buf = [0_u8; crate::SWV_HEADER_LEN];
    file.read_exact(&mut buf).ok()?;
    let header = crate::SwvHeader::decode_slice(&buf).ok()?;
    if header.kind.as_str() != expected_kind {
        return None;
    }
    Some((header.price_scale, header.qty_scale))
}

pub(crate) fn sqlite_err(context: String, err: rusqlite::Error) -> VaultError {
    let damaged = matches!(
        err.sqlite_error_code(),
        Some(ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt)
    );
    let hint = if damaged {
        ". The list of the saved prices, `catalog.db` in the vault folder, is damaged. Move it to another folder; prices \
         are then downloaded again when they are needed"
    } else {
        ""
    };
    VaultError::Sqlite {
        context,
        message: format!("{err}{hint}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn meta(
        instrument: &InstrumentId,
        kind: SegmentKind,
        period: &str,
        min_ts_ns: i64,
        max_ts_ns: i64,
        crc32: u32,
    ) -> SegmentMeta {
        SegmentMeta {
            instrument: instrument.clone(),
            kind,
            period: period.to_string(),
            rel_path: format!(
                "segments/{}/{}/{}/{period}.swv",
                instrument.venue(),
                instrument.symbol(),
                kind.as_str()
            ),
            price_scale: 2,
            qty_scale: 4,
            record_count: 10,
            min_ts_ns,
            max_ts_ns,
            crc32,
            byte_len: 592,
            updated_at_ns: 9_999,
        }
    }

    #[test]
    fn a_damaged_catalog_says_what_to_do() {
        let folder = std::env::temp_dir().join(format!("stockwise-catalog-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("catalog.db");
        std::fs::write(&path, "no database, but longer than nothing").unwrap();
        let err = Catalog::open(&path).err().unwrap().to_string();
        assert!(err.contains("Move it to another folder"), "{err}");
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn catalog_in_memory_upsert_update_list_and_find() {
        let cat = Catalog::open_in_memory().unwrap();
        let btc: InstrumentId = "BINANCE:BTCUSDT".parse().unwrap();
        let aapl: InstrumentId = "ALPACA:AAPL".parse().unwrap();

        let jan = meta(&btc, SegmentKind::Bars1m, "2026-01", 100, 200, 0xCAFE_BABE);
        let feb = meta(&btc, SegmentKind::Bars1m, "2026-02", 201, 400, 0xDEAD_BEEF);
        let aapl_jan = meta(&aapl, SegmentKind::Bars1d, "2026-01", 100, 500, 0x1234_5678);

        cat.upsert_segment(&jan).unwrap();
        cat.upsert_segment(&feb).unwrap();
        cat.upsert_segment(&aapl_jan).unwrap();

        assert_eq!(cat.list_segments(None).unwrap().len(), 3);
        assert_eq!(cat.list_segments(Some(&btc)).unwrap().len(), 2);
        assert_eq!(cat.get_instrument_scales(&btc).unwrap(), Some((2, 4)));

        // Range overlap query
        let hit = cat
            .find_segments(&btc, SegmentKind::Bars1m, 150, 250)
            .unwrap();
        assert_eq!(hit.len(), 2);
        assert_eq!(hit[0].period, "2026-01");
        assert_eq!(hit[1].period, "2026-02");

        let only_feb = cat
            .find_segments(&btc, SegmentKind::Bars1m, 201, 300)
            .unwrap();
        assert_eq!(only_feb.len(), 1);
        assert_eq!(only_feb[0].period, "2026-02");

        // Upsert overwrites cleanly (including high-bit u32 CRC32)
        let mut feb_updated = feb;
        feb_updated.record_count = 25;
        feb_updated.crc32 = 0xFFFF_0001;
        cat.upsert_segment(&feb_updated).unwrap();
        let after = cat
            .find_segments(&btc, SegmentKind::Bars1m, 201, 400)
            .unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].record_count, 25);
        assert_eq!(after[0].crc32, 0xFFFF_0001);
    }

    #[test]
    fn catalog_preserves_distinct_per_segment_scales() {
        let cat = Catalog::open_in_memory().unwrap();
        let btc: InstrumentId = "BINANCE:BTCUSDT".parse().unwrap();

        let mut jan = meta(&btc, SegmentKind::Bars1m, "2026-01", 100, 200, 0x1111);
        jan.price_scale = 2;
        jan.qty_scale = 4;

        let mut feb = meta(&btc, SegmentKind::Bars1m, "2026-02", 201, 300, 0x2222);
        feb.price_scale = 3;
        feb.qty_scale = 6;

        cat.upsert_segment(&jan).unwrap();
        cat.upsert_segment(&feb).unwrap();

        let listed = cat.list_segments(Some(&btc)).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!((listed[0].price_scale, listed[0].qty_scale), (2, 4));
        assert_eq!((listed[1].price_scale, listed[1].qty_scale), (3, 6));

        let found = cat
            .find_segments(&btc, SegmentKind::Bars1m, 100, 300)
            .unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!((found[0].price_scale, found[0].qty_scale), (2, 4));
        assert_eq!((found[1].price_scale, found[1].qty_scale), (3, 6));

        // Updating February keeps January's scales intact
        feb.price_scale = 5;
        feb.qty_scale = 8;
        cat.upsert_segment(&feb).unwrap();
        let after = cat.list_segments(Some(&btc)).unwrap();
        assert_eq!((after[0].price_scale, after[0].qty_scale), (2, 4));
        assert_eq!((after[1].price_scale, after[1].qty_scale), (5, 8));
    }

    #[test]
    fn catalog_migrates_legacy_segments_table_without_scale_columns() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "stockwise-vault-migrate-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("catalog.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE instruments (
                     venue TEXT NOT NULL,
                     symbol TEXT NOT NULL,
                     price_scale INTEGER NOT NULL,
                     qty_scale INTEGER NOT NULL,
                     PRIMARY KEY (venue, symbol)
                 );
                 CREATE TABLE segments (
                     venue TEXT NOT NULL,
                     symbol TEXT NOT NULL,
                     kind TEXT NOT NULL,
                     period TEXT NOT NULL,
                     rel_path TEXT NOT NULL,
                     record_count INTEGER NOT NULL,
                     min_ts_ns INTEGER NOT NULL,
                     max_ts_ns INTEGER NOT NULL,
                     crc32 INTEGER NOT NULL,
                     byte_len INTEGER NOT NULL,
                     updated_at_ns INTEGER NOT NULL,
                     PRIMARY KEY (venue, symbol, kind, period)
                 );
                 INSERT INTO instruments VALUES ('ALPACA', 'AAPL', 2, 4);
                 INSERT INTO segments VALUES (
                     'ALPACA', 'AAPL', 'bars_1d', '2026-01',
                     'segments/ALPACA/AAPL/bars_1d/2026-01.swv',
                     1, 100, 200, 42, 88, 999
                 );",
            )
            .unwrap();
        }
        let cat = Catalog::open(&db_path).unwrap();
        let rows = cat.list_segments(None).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].price_scale, rows[0].qty_scale), (2, 4));
        assert_eq!(schema_version(&cat.lock_conn().unwrap()), Ok(1));
        drop(cat);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn catalog_migration_rolls_back_atomically_on_failure() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "stockwise-vault-migrate-rollback-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("catalog.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE instruments (
                     venue TEXT NOT NULL,
                     symbol TEXT NOT NULL,
                     price_scale INTEGER NOT NULL,
                     qty_scale INTEGER NOT NULL,
                     PRIMARY KEY (venue, symbol)
                 );
                 CREATE TABLE segments (
                     venue TEXT NOT NULL,
                     symbol TEXT NOT NULL,
                     kind TEXT NOT NULL,
                     period TEXT NOT NULL,
                     rel_path TEXT NOT NULL,
                     record_count INTEGER NOT NULL,
                     min_ts_ns INTEGER NOT NULL,
                     max_ts_ns INTEGER NOT NULL,
                     crc32 INTEGER NOT NULL,
                     byte_len INTEGER NOT NULL,
                     updated_at_ns INTEGER NOT NULL,
                     PRIMARY KEY (venue, symbol, kind, period)
                 );
                 INSERT INTO instruments VALUES ('ALPACA', 'AAPL', 2, 4);
                 INSERT INTO segments VALUES (
                     'ALPACA', 'AAPL', 'bars_1d', '2026-01',
                     'segments/ALPACA/AAPL/bars_1d/2026-01.swv',
                     1, 100, 200, 42, 88, 999
                 );
                 CREATE TRIGGER fail_scale_backfill
                 BEFORE UPDATE ON segments
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated backfill failure');
                 END;",
            )
            .unwrap();
        }

        let err = Catalog::open(&db_path).unwrap_err();
        assert!(matches!(err, VaultError::Sqlite { .. }));

        let conn = Connection::open(&db_path).unwrap();
        let mut stmt = conn.prepare("PRAGMA table_info(segments)").unwrap();
        let cols: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(!cols.iter().any(|c| c == "price_scale"));
        assert!(!cols.iter().any(|c| c == "qty_scale"));
        drop(stmt);
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn catalog_migration_recovers_scales_from_swv_headers_with_fallback() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "stockwise-vault-migrate-hdr-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let write_hdr = |rel: &str, kind: SegmentKind, ps: u8, qs: u8| {
            let p = dir.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            let hdr = crate::SwvHeader::try_new(kind, ps, qs, 0, 0).unwrap();
            std::fs::write(&p, hdr.try_encode().unwrap()).unwrap();
        };

        let rel_jan = "segments/ALPACA/AAPL/bars_1m/2026-01.swv";
        let rel_feb = "segments/ALPACA/AAPL/bars_1m/2026-02.swv";
        let rel_mar = "segments/ALPACA/AAPL/bars_1m/2026-03.swv"; // intentionally missing on disk
        let rel_apr = "segments/ALPACA/AAPL/bars_1m/2026-04.swv"; // mismatched header kind
        write_hdr(rel_jan, SegmentKind::Bars1m, 2, 2);
        write_hdr(rel_feb, SegmentKind::Bars1m, 3, 4);
        write_hdr(rel_apr, SegmentKind::Ticks, 7, 8);

        let db_path = dir.join("catalog.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(&format!(
                "CREATE TABLE instruments (
                     venue TEXT NOT NULL,
                     symbol TEXT NOT NULL,
                     price_scale INTEGER NOT NULL,
                     qty_scale INTEGER NOT NULL,
                     PRIMARY KEY (venue, symbol)
                 );
                 CREATE TABLE segments (
                     venue TEXT NOT NULL,
                     symbol TEXT NOT NULL,
                     kind TEXT NOT NULL,
                     period TEXT NOT NULL,
                     rel_path TEXT NOT NULL,
                     record_count INTEGER NOT NULL,
                     min_ts_ns INTEGER NOT NULL,
                     max_ts_ns INTEGER NOT NULL,
                     crc32 INTEGER NOT NULL,
                     byte_len INTEGER NOT NULL,
                     updated_at_ns INTEGER NOT NULL,
                     PRIMARY KEY (venue, symbol, kind, period)
                 );
                 INSERT INTO instruments VALUES ('ALPACA', 'AAPL', 5, 6);
                 INSERT INTO segments VALUES ('ALPACA', 'AAPL', 'bars_1m', '2026-01', '{rel_jan}', 0, 0, 0, 0, 32, 1);
                 INSERT INTO segments VALUES ('ALPACA', 'AAPL', 'bars_1m', '2026-02', '{rel_feb}', 0, 0, 0, 0, 32, 1);
                 INSERT INTO segments VALUES ('ALPACA', 'AAPL', 'bars_1m', '2026-03', '{rel_mar}', 0, 0, 0, 0, 32, 1);
                 INSERT INTO segments VALUES ('ALPACA', 'AAPL', 'bars_1m', '2026-04', '{rel_apr}', 0, 0, 0, 0, 32, 1);"
            ))
            .unwrap();
        }

        let cat = Catalog::open_with_root(&db_path, Some(&dir)).unwrap();
        let rows = cat.list_segments(None).unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!((rows[0].price_scale, rows[0].qty_scale), (2, 2));
        assert_eq!((rows[1].price_scale, rows[1].qty_scale), (3, 4));
        assert_eq!((rows[2].price_scale, rows[2].qty_scale), (5, 6));
        assert_eq!((rows[3].price_scale, rows[3].qty_scale), (5, 6));
        drop(cat);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_catalog_of_a_newer_version_is_refused_and_not_changed() {
        let dir = std::env::temp_dir().join(format!("stockwise-newer-cat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("catalog.db");
        let newer = Connection::open(&path).unwrap();
        newer
            .execute_batch("CREATE TABLE brand_new (x); PRAGMA user_version = 2;")
            .unwrap();
        let err = Catalog::open(&path).unwrap_err();
        assert!(
            matches!(err, VaultError::NewerCatalog { found: 2, .. }),
            "{err}"
        );
        assert!(err.to_string().contains("update stockwise"), "{err}");
        let tables: i64 = newer
            .query_row("SELECT COUNT(*) FROM sqlite_master", [], |row| row.get(0))
            .unwrap();
        assert_eq!(tables, 1);
        drop(newer);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn programs_that_create_the_same_catalog_wait_for_each_other() {
        let name = format!("stockwise-vault-first-open-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        for round in 0..5 {
            let _ = std::fs::remove_dir_all(&dir);
            let path = dir.join("catalog.db");
            let start = std::sync::Barrier::new(6);
            std::thread::scope(|scope| {
                for _ in 0..6 {
                    scope.spawn(|| {
                        start.wait();
                        let opened = Catalog::open(&path);
                        assert!(opened.is_ok(), "round {round}: {opened:?}");
                    });
                }
            });
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn catalog_file_enables_wal_mode() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "stockwise-vault-cat-{}-{nanos}",
            std::process::id()
        ));
        let db_path = dir.join("catalog.db");
        let cat = Catalog::open(&db_path).unwrap();
        assert_eq!(cat.journal_mode().unwrap().to_ascii_lowercase(), "wal");
        drop(cat);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
