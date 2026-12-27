//! Saved files that are damaged or gone. They are moved out of the way, never deleted, and their
//! month counts as not downloaded, so that the next download brings it back. Until it does, the
//! catalog still lists the month, so that a program that is stopped in between leaves a month that is
//! known to be gone, and not a hole that nothing tells of.

use crate::segment::{
    read_bars_segment, read_book_l2_segment, read_ticks_segment, verify_segment_file,
};
use crate::vault::{fits_catalog, now_unix_ns, resolve_segment_path, sanitize_path_component};
use crate::{SegmentKind, SegmentMeta, Vault, VaultError};
use chrono::{Months, NaiveDate};
use std::path::{Path, PathBuf};
use stockwise_types::{InstrumentId, private_fs};

/// One month of a series whose file cannot be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Damaged {
    /// UTC month, `YYYY-MM`.
    pub period: String,
    /// First and last nanosecond of the month.
    pub range: (i64, i64),
    /// From the open of its first record to the end of its last, as far as the catalog knows; else
    /// the whole month.
    pub span: (i64, i64),
    /// How many records it had, or 0 when the catalog does not list the file.
    pub records: u64,
    /// Where the file is, or was.
    pub path: PathBuf,
    /// What is wrong with the file, or `None` when there is none.
    pub reason: Option<VaultError>,
}

/// A month whose file [`Vault::set_aside_damaged`] took out of a series.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetAside {
    /// What was wrong.
    pub damaged: Damaged,
    /// Where the damaged file is now, or `None` when there was no file any more.
    pub kept_as: Option<PathBuf>,
}

/// First and last nanosecond of a `YYYY-MM` month.
pub(crate) fn month_range(period: &str) -> Option<(i64, i64)> {
    let first = NaiveDate::parse_from_str(&format!("{period}-01"), "%Y-%m-%d").ok()?;
    let start = |day: NaiveDate| day.and_hms_opt(0, 0, 0)?.and_utc().timestamp_nanos_opt();
    let next = first.checked_add_months(Months::new(1))?;
    Some((start(first)?, start(next)? - 1))
}

impl Damaged {
    /// Whether the month touches `[from_ns, to_ns]`.
    #[must_use]
    pub fn touches(&self, (from_ns, to_ns): (i64, i64)) -> bool {
        self.range.0 <= to_ns && from_ns <= self.range.1
    }
}

/// What is wrong with the file at `path`. An error when it cannot be told, for example because the
/// disk does not answer, or the file belongs to someone else or to a newer StockWise: such a file may
/// be fine.
///
/// The checksum does not cover the header, so that has to fit the catalog. A file with another
/// checksum is newer than its row in the catalog, which is no damage.
fn check(
    path: &Path,
    instrument: &InstrumentId,
    kind: SegmentKind,
    listed: Option<&SegmentMeta>,
) -> Result<Option<VaultError>, VaultError> {
    let read = || {
        let (header, byte_len) = verify_segment_file(path)?;
        if let Some(meta) = listed.filter(|meta| meta.crc32 == header.crc32) {
            fits_catalog(&header, byte_len, meta)?;
        }
        match kind {
            SegmentKind::Bars1m | SegmentKind::Bars1d => {
                read_bars_segment(path, instrument).map(drop)
            }
            SegmentKind::Ticks => read_ticks_segment(path, instrument).map(drop),
            SegmentKind::BookL2 => read_book_l2_segment(path).map(drop),
        }
    };
    match read() {
        Ok(()) => Ok(None),
        Err(err @ (VaultError::Io { .. } | VaultError::NewerSegment(_))) => Err(err),
        Err(err) => Ok(Some(err)),
    }
}

fn exists(path: &Path) -> Result<bool, VaultError> {
    path.try_exists().map_err(|err| VaultError::Io {
        context: format!("look for {}", path.display()),
        message: err.to_string(),
    })
}

impl Vault {
    /// The months of a series whose files are damaged or gone, oldest first. Changes nothing.
    pub fn damaged(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
    ) -> Result<Vec<Damaged>, VaultError> {
        let id = &instrument.canonical();
        let mut files = Vec::new();
        for meta in self.catalog().list_segments(Some(id))? {
            if meta.kind == kind {
                let path = resolve_segment_path(self.root(), &meta.rel_path)?;
                files.push((meta.period.clone(), Some(meta), path));
            }
        }
        // A file that the catalog does not list blocks its month as well: new bars are merged into it.
        let folder = self
            .root()
            .join("segments")
            .join(sanitize_path_component(id.venue())?)
            .join(sanitize_path_component(id.symbol())?)
            .join(kind.as_str());
        let io = |err: std::io::Error| VaultError::Io {
            context: format!("list {}", folder.display()),
            message: err.to_string(),
        };
        let entries = match std::fs::read_dir(&folder) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            entries => Some(entries.map_err(io)?),
        };
        for entry in entries.into_iter().flatten() {
            let path = entry.map_err(io)?.path();
            let month = path.file_stem().and_then(|stem| stem.to_str());
            if path.extension().is_some_and(|e| e == "swv")
                && let Some(month) = month.filter(|m| month_range(m).is_some())
                && !files.iter().any(|(_, _, listed)| *listed == path)
            {
                files.push((month.to_string(), None, path));
            }
        }
        let mut found = Vec::new();
        for (period, meta, path) in files {
            let reason = if exists(&path)? {
                match check(&path, id, kind, meta.as_ref())? {
                    None => continue,
                    reason => reason,
                }
            } else {
                None
            };
            let range = month_range(&period).ok_or_else(|| VaultError::InvalidRecord {
                reason: format!("unknown month `{period}` for {id}"),
            })?;
            found.push(Damaged {
                period,
                range,
                span: meta.as_ref().map_or(range, |m| (m.min_ts_ns, m.max_ts_ns)),
                records: meta.map_or(0, |m| m.record_count),
                path,
                reason,
            });
        }
        found.sort_by_key(|d| d.range.0);
        Ok(found)
    }

    /// Move the damaged files of a series whose month touches `range` into the folder
    /// `set-aside`, and forget that those months were downloaded. Nothing is deleted.
    /// [`Vault::damaged`] still finds the months, as gone, until their bars are saved again or
    /// [`Vault::forget_gone`] gives them up.
    pub fn set_aside_damaged(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
        range: (i64, i64),
    ) -> Result<Vec<SetAside>, VaultError> {
        let id = &instrument.canonical();
        // Another program can have repaired it by now, so look again once nobody else writes.
        let _writer = self.lock_writer()?;
        let mut done = Vec::new();
        for damaged in self.damaged(id, kind)? {
            if !damaged.touches(range) {
                continue;
            }
            self.catalog().cut_coverage(id, kind, damaged.range)?;
            self.keep_known(id, kind, &damaged)?;
            let kept_as = match damaged.reason {
                Some(_) => Some(self.move_aside(id, kind, &damaged)?),
                None => None,
            };
            done.push(SetAside { damaged, kept_as });
        }
        Ok(done)
    }

    /// List a damaged month in the catalog, without records, when it is not listed. Else nothing would
    /// tell of it once its file is moved.
    fn keep_known(
        &self,
        id: &InstrumentId,
        kind: SegmentKind,
        damaged: &Damaged,
    ) -> Result<(), VaultError> {
        if self
            .catalog()
            .get_segment(id, kind, &damaged.period)?
            .is_some()
        {
            return Ok(());
        }
        self.catalog().upsert_segment(&SegmentMeta {
            instrument: id.clone(),
            kind,
            period: damaged.period.clone(),
            rel_path: self.relative_segment_path(id, kind, &damaged.period)?,
            price_scale: 0,
            qty_scale: 0,
            record_count: 0,
            min_ts_ns: damaged.range.0,
            max_ts_ns: damaged.range.1,
            crc32: 0,
            byte_len: 0,
            updated_at_ns: now_unix_ns(),
        })
    }

    /// Give up the months of a series that touch `range` and have no file any more, once everything
    /// that could be found for them is saved.
    pub fn forget_gone(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
        range: (i64, i64),
    ) -> Result<(), VaultError> {
        let id = &instrument.canonical();
        let _writer = self.lock_writer()?;
        for damaged in self.damaged(id, kind)? {
            if damaged.reason.is_none() && damaged.touches(range) {
                self.catalog()
                    .forget_month(id, kind, &damaged.period, damaged.range)?;
            }
        }
        Ok(())
    }

    fn move_aside(
        &self,
        id: &InstrumentId,
        kind: SegmentKind,
        damaged: &Damaged,
    ) -> Result<PathBuf, VaultError> {
        let io = |context: String| {
            move |err: std::io::Error| VaultError::Io {
                context,
                message: err.to_string(),
            }
        };
        let aside = self.root().join("set-aside");
        private_fs::create_dir_all(&aside).map_err(io(format!("create {}", aside.display())))?;
        let to = aside.join(format!(
            "{}-{}-{}-{}-{}.swv",
            sanitize_path_component(id.venue())?,
            sanitize_path_component(id.symbol())?,
            kind.as_str(),
            damaged.period,
            now_unix_ns()
        ));
        std::fs::rename(&damaged.path, &to)
            .map_err(io(format!("move {}", damaged.path.display())))?;
        Ok(to)
    }

    /// Forget that `[from_ns, to_ns]` of a series was downloaded; its bars stay.
    pub fn cut_coverage(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<(), VaultError> {
        let _writer = self.lock_writer()?;
        self.catalog()
            .cut_coverage(&instrument.canonical(), kind, (from_ns, to_ns))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::Decimal;
    use stockwise_types::{Bar, Price, Qty, SessionState, Tick};

    const DAY_NS: i64 = 86_400 * 1_000_000_000;
    const D1: SegmentKind = SegmentKind::Bars1d;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let name = format!("sw_vault_damage_{tag}_{}", std::process::id());
            let dir = Self(std::env::temp_dir().join(name));
            let _ = std::fs::remove_dir_all(&dir.0);
            dir
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn ko() -> InstrumentId {
        "KO".parse().unwrap()
    }

    /// Bars of the first three months of 1970, all of them downloaded.
    fn filled(dir: &TempDir) -> Vault {
        let vault = Vault::open(&dir.0).unwrap();
        let price = Price::try_new(Decimal::TEN).unwrap();
        let bars: Vec<Bar> = (0..90)
            .map(|day| Bar {
                instrument: ko(),
                open_ts_ns: day * DAY_NS,
                close_ts_ns: (day + 1) * DAY_NS - 1,
                open: price,
                high: price,
                low: price,
                close: price,
                volume: Decimal::ONE,
            })
            .collect();
        vault.write_bars(&ko(), D1, &bars).unwrap();
        vault.add_coverage(&ko(), D1, 0, 90 * DAY_NS - 1).unwrap();
        vault
    }

    fn file(dir: &TempDir, month: &str) -> PathBuf {
        dir.0.join(format!("segments/AUTO/KO/bars_1d/{month}.swv"))
    }

    fn months(found: &[Damaged]) -> Vec<(&str, u64, bool)> {
        found
            .iter()
            .map(|d| (d.period.as_str(), d.records, d.reason.is_some()))
            .collect()
    }

    #[test]
    fn only_the_damaged_month_asked_for_is_set_aside_and_forgotten() {
        let dir = TempDir::new("month");
        let vault = filled(&dir);
        assert_eq!(vault.damaged(&ko(), D1).unwrap(), []);
        std::fs::write(file(&dir, "1970-02"), b"junk").unwrap();
        std::fs::remove_file(file(&dir, "1970-03")).unwrap();
        let found = vault.damaged(&ko(), D1).unwrap();
        let both = [("1970-02", 28, true), ("1970-03", 31, false)];
        assert_eq!(months(&found), both);

        let february = (31 * DAY_NS, 59 * DAY_NS - 1);
        assert_eq!(found[0].range, february);
        // The last day of January is another month.
        let january = (30 * DAY_NS, 31 * DAY_NS - 1);
        assert_eq!(vault.set_aside_damaged(&ko(), D1, january).unwrap(), []);
        let done = vault
            .set_aside_damaged(&ko(), D1, (40 * DAY_NS, 41 * DAY_NS))
            .unwrap();
        assert_eq!(done.len(), 1);
        let kept = done[0].kept_as.as_ref().unwrap();
        assert!(kept.starts_with(dir.0.join("set-aside")));
        assert_eq!(std::fs::read(kept).unwrap(), b"junk");
        assert_eq!(
            vault.coverage(&ko(), D1).unwrap(),
            [(0, february.0 - 1), (february.1 + 1, 90 * DAY_NS - 1)]
        );

        let done = vault
            .set_aside_damaged(&ko(), D1, (i64::MIN, i64::MAX))
            .unwrap();
        assert_eq!(done.last().unwrap().kept_as, None);
        vault.forget_gone(&ko(), D1, (i64::MIN, i64::MAX)).unwrap();
        assert_eq!(vault.damaged(&ko(), D1).unwrap(), []);
        assert_eq!(vault.coverage(&ko(), D1).unwrap(), [(0, february.0 - 1)]);
        let left = vault.read_bars(&ko(), D1, i64::MIN, i64::MAX).unwrap();
        assert_eq!(left.len(), 31);
        // The last nanosecond of all belongs to the cut as well.
        vault.add_coverage(&ko(), D1, i64::MIN, i64::MAX).unwrap();
        vault.cut_coverage(&ko(), D1, i64::MIN, i64::MAX).unwrap();
        assert_eq!(vault.coverage(&ko(), D1).unwrap(), []);
    }

    #[test]
    fn a_month_set_aside_counts_as_gone_until_it_is_saved_again_or_given_up() {
        let dir = TempDir::new("until");
        let vault = filled(&dir);
        let february = vault
            .read_bars(&ko(), D1, 31 * DAY_NS, 59 * DAY_NS - 1)
            .unwrap();
        let all = (i64::MIN, i64::MAX);
        for month in ["1970-02", "1970-03"] {
            std::fs::write(file(&dir, month), b"junk").unwrap();
        }
        vault.set_aside_damaged(&ko(), D1, all).unwrap();
        // The program can be killed here.
        let vault = Vault::open(&dir.0).unwrap();
        let gone = [("1970-02", 28, false), ("1970-03", 31, false)];
        assert_eq!(months(&vault.damaged(&ko(), D1).unwrap()), gone);
        assert_eq!(vault.coverage(&ko(), D1).unwrap(), [(0, 31 * DAY_NS - 1)]);
        vault.write_bars(&ko(), D1, &february).unwrap();
        assert_eq!(months(&vault.damaged(&ko(), D1).unwrap()), gone[1..]);
        vault.forget_gone(&ko(), D1, all).unwrap();
        assert_eq!(vault.damaged(&ko(), D1).unwrap(), []);
        let left = vault.read_bars(&ko(), D1, i64::MIN, i64::MAX).unwrap();
        assert_eq!(left.len(), 59);
    }

    #[test]
    fn a_damaged_file_that_the_catalog_does_not_list_is_found() {
        let dir = TempDir::new("unlisted");
        drop(filled(&dir));
        for name in ["catalog.db", "catalog.db-wal", "catalog.db-shm"] {
            let _ = std::fs::remove_file(dir.0.join(name));
        }
        std::fs::write(file(&dir, "1970-02"), b"junk").unwrap();
        let vault = Vault::open(&dir.0).unwrap();
        let found = vault.damaged(&ko(), D1).unwrap();
        assert_eq!(months(&found), [("1970-02", 0, true)]);
        let all = (i64::MIN, i64::MAX);
        assert_eq!(vault.set_aside_damaged(&ko(), D1, all).unwrap().len(), 1);
        let gone = vault.damaged(&ko(), D1).unwrap();
        assert_eq!(months(&gone), [("1970-02", 0, false)]);
        assert_eq!(gone[0].span, gone[0].range);
        vault.forget_gone(&ko(), D1, all).unwrap();
        assert_eq!(vault.damaged(&ko(), D1).unwrap(), []);
    }

    #[test]
    fn readable_months_are_read_and_the_damaged_ones_named() {
        let dir = TempDir::new("undamaged");
        let vault = filled(&dir);
        std::fs::write(file(&dir, "1970-02"), b"junk").unwrap();
        assert!(vault.read_bars(&ko(), D1, i64::MIN, i64::MAX).is_err());
        let (bars, damaged) = vault.read_undamaged(&ko(), D1).unwrap();
        assert_eq!((bars.len(), damaged.len()), (62, 1));
        assert!(file(&dir, "1970-02").exists(), "reading moves nothing");
    }

    /// A session in Sydney opens on the evening before in UTC, so its bar ends in the next month.
    #[test]
    fn a_damaged_month_does_not_block_the_next_one() {
        let dir = TempDir::new("sydney");
        let vault = filled(&dir);
        let mut bar = vault.read_bars(&ko(), D1, 0, 0).unwrap().remove(0);
        bar.open_ts_ns = 31 * DAY_NS - 3_600_000_000_000;
        bar.close_ts_ns = bar.open_ts_ns + DAY_NS / 4;
        vault.write_bars(&ko(), D1, &[bar]).unwrap();
        std::fs::write(file(&dir, "1970-01"), b"junk").unwrap();
        let february = vault.read_bars(&ko(), D1, 31 * DAY_NS, 59 * DAY_NS - 1);
        assert_eq!(february.unwrap().len(), 28);
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_opened_is_not_taken_for_damaged() {
        let dir = TempDir::new("locked");
        let vault = filled(&dir);
        // Reading a folder fails with an error of the system, whoever runs the test.
        std::fs::remove_file(file(&dir, "1970-02")).unwrap();
        std::fs::create_dir(file(&dir, "1970-02")).unwrap();
        assert!(matches!(
            vault.damaged(&ko(), D1),
            Err(VaultError::Io { .. })
        ));
    }

    #[test]
    fn a_file_of_a_newer_version_is_not_taken_for_damaged() {
        let dir = TempDir::new("newer");
        let vault = filled(&dir);
        let mut bytes = std::fs::read(file(&dir, "1970-02")).unwrap();
        bytes[..4].copy_from_slice(b"SWV2");
        std::fs::write(file(&dir, "1970-02"), &bytes).unwrap();
        let all = (i64::MIN, i64::MAX);
        let newer = VaultError::NewerSegment('2');
        assert_eq!(vault.damaged(&ko(), D1), Err(newer.clone()));
        assert_eq!(vault.set_aside_damaged(&ko(), D1, all), Err(newer));
        assert!(file(&dir, "1970-02").exists());
    }

    #[test]
    fn recorded_ticks_are_set_aside_too() {
        let dir = TempDir::new("ticks");
        let vault = Vault::open(&dir.0).unwrap();
        let tick = Tick {
            instrument: ko(),
            ts_ns: DAY_NS,
            last: Price::try_new(Decimal::TEN).unwrap(),
            size: Qty::new(Decimal::ONE),
            bid: None,
            ask: None,
            session: SessionState::Regular,
        };
        let ticks = std::slice::from_ref(&tick);
        vault.write_ticks(&ko(), ticks).unwrap();
        let path = dir.0.join("segments/AUTO/KO/ticks/1970-01.swv");
        std::fs::write(&path, b"junk").unwrap();
        assert!(vault.write_ticks(&ko(), ticks).is_err());
        let all = (i64::MIN, i64::MAX);
        let done = vault
            .set_aside_damaged(&ko(), SegmentKind::Ticks, all)
            .unwrap();
        assert_eq!(done.len(), 1);
        vault.write_ticks(&ko(), ticks).unwrap();
        assert_eq!(vault.read_ticks(&ko(), 0, i64::MAX).unwrap(), [tick]);
    }
}
