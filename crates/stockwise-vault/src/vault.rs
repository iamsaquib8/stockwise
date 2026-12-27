//! High-level partitioned `.swv` market-data vault API.

use crate::catalog::{Catalog, SegmentMeta};
use crate::damage::{Damaged, month_range};
use crate::segment::{
    ensure_bar_kind, fit_bars, fit_ticks, infer_bars_scales, infer_ticks_scales, read_bars_segment,
    read_book_l2_segment, read_ticks_segment, verify_segment_file, write_bars_segment,
    write_ticks_segment,
};
use crate::{SegmentKind, SwvHeader, VaultError};
use chrono::{DateTime, Datelike};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use stockwise_types::{Bar, Dividend, InstrumentId, Tick, TypesError, folders, private_fs};

const NANOS_PER_SEC: i64 = 1_000_000_000;

/// Held while writing; both locks are released on drop.
pub(crate) struct WriterLock<'a> {
    _file: fs::File,
    _thread: std::sync::MutexGuard<'a, ()>,
}

/// Open `path` owner-only and take an exclusive lock on it, waiting for other holders.
fn lock_file(path: &Path) -> std::io::Result<fs::File> {
    let file = match private_fs::create_new(path) {
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            fs::OpenOptions::new().write(true).open(path)?
        }
        created => created?,
    };
    match file.lock() {
        Err(err) if err.kind() == std::io::ErrorKind::Unsupported => {
            static WARN: std::sync::Once = std::sync::Once::new();
            WARN.call_once(|| {
                eprintln!(
                    "warning: this filesystem cannot lock files; do not run two vault writers at once"
                );
            });
        }
        locked => locked?,
    }
    Ok(file)
}

/// What makes two bars of a series the same bar: the UTC day for daily bars,
/// otherwise the opening timestamp.
#[must_use]
pub fn series_key(kind: SegmentKind, open_ts_ns: i64) -> i64 {
    if kind == SegmentKind::Bars1d {
        open_ts_ns.div_euclid(86_400 * NANOS_PER_SEC)
    } else {
        open_ts_ns
    }
}

/// A segment file on disk that the catalog does not list yet.
struct WrittenPeriod {
    meta: SegmentMeta,
    path: PathBuf,
    existed: bool,
    legacy: Option<(String, PathBuf)>,
}

/// Write the bars of one month to `path`, the oldest first, and describe the file for the catalog.
fn write_month(
    path: &Path,
    rel_path: String,
    instrument: &InstrumentId,
    kind: SegmentKind,
    period: String,
    mut bars: Vec<Bar>,
) -> Result<SegmentMeta, VaultError> {
    fit_bars(&mut bars)?;
    let (price_scale, qty_scale) = infer_bars_scales(&bars)?;
    let (header, byte_len) = write_bars_segment(path, kind, price_scale, qty_scale, &bars)?;
    let min_ts_ns = bars.first().map_or(0, |b| b.open_ts_ns);
    Ok(SegmentMeta {
        instrument: instrument.clone(),
        kind,
        period,
        rel_path,
        price_scale: header.price_scale,
        qty_scale: header.qty_scale,
        record_count: header.record_count,
        min_ts_ns,
        max_ts_ns: bars
            .iter()
            .map(|b| b.close_ts_ns)
            .max()
            .unwrap_or(min_ts_ns),
        crc32: header.crc32,
        byte_len,
        updated_at_ns: now_unix_ns(),
    })
}

/// Check `bars` and split them by UTC month.
pub(crate) fn partition_bars(
    instrument: &InstrumentId,
    kind: SegmentKind,
    bars: &[Bar],
) -> Result<BTreeMap<String, Vec<Bar>>, VaultError> {
    ensure_bar_kind(kind)?;
    let mut partitions: BTreeMap<String, Vec<Bar>> = BTreeMap::new();
    for bar in bars {
        if &bar.instrument != instrument {
            return Err(VaultError::Types(TypesError::InstrumentMismatch {
                expected: instrument.clone(),
                actual: bar.instrument.clone(),
            }));
        }
        bar.validate()?;
        let period = utc_period(bar.open_ts_ns)?;
        partitions.entry(period).or_default().push(bar.clone());
    }
    Ok(partitions)
}

/// Per-segment integrity check report returned by [`Vault::verify_all`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyResult {
    /// Catalog metadata row checked against disk.
    pub segment: SegmentMeta,
    /// `true` when the segment file exists, matches catalog metadata, and passes CRC32.
    pub ok: bool,
    /// Error description when `ok == false`.
    pub error: Option<String>,
    /// `ok` is `false` only because a newer StockWise wrote the file, so it must not be replaced.
    #[serde(skip)]
    pub newer: bool,
}

/// Local market-data vault combining partitioned `.swv` files and a SQLite WAL catalog.
#[derive(Debug)]
pub struct Vault {
    root: PathBuf,
    segments_dir: PathBuf,
    catalog: Catalog,
    write_lock: Mutex<()>,
}

impl Vault {
    /// Open (or initialize) a vault at `root`, creating `segments/` and `catalog.db`.
    pub fn open(root: &Path) -> Result<Self, VaultError> {
        let segments_dir = root.join("segments");
        private_fs::create_dir_all(&segments_dir).map_err(|err| VaultError::Io {
            context: format!("create vault segments dir {}", segments_dir.display()),
            message: err.to_string(),
        })?;
        let catalog = Catalog::open_with_root(&root.join("catalog.db"), Some(root))?;
        private_fs::tighten(&root.join("writer.lock"));
        let vault = Self {
            root: root.to_path_buf(),
            segments_dir,
            catalog,
            write_lock: Mutex::new(()),
        };
        vault.merge_names()?;
        Ok(vault)
    }

    /// Where the user's saved prices are, see [`folders`].
    #[must_use]
    pub fn default_dir() -> PathBuf {
        folders::data_dir().join("vault")
    }

    /// Root directory containing `segments/` and `catalog.db`.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Access the underlying SQLite WAL [`Catalog`].
    #[must_use]
    pub fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    /// [`Self::write_bars`] with prices as the files keep them.
    pub(crate) fn write_bars_stored(
        &self,
        _writer: &WriterLock<'_>,
        instrument: &InstrumentId,
        kind: SegmentKind,
        bars: &[Bar],
    ) -> Result<Vec<SegmentMeta>, VaultError> {
        let partitions = partition_bars(instrument, kind, bars)?;
        if partitions.is_empty() {
            return Ok(Vec::new());
        }
        let mut written = Vec::with_capacity(partitions.len());
        for (period, incoming) in partitions {
            let file = self.write_period(instrument, kind, period, incoming)?;
            self.upsert_segment_with_recovery(&file.meta, &file.path, file.existed)?;
            self.cleanup_superseded_legacy(file.legacy.as_ref(), &file.meta)?;
            written.push(file.meta);
        }
        Ok(written)
    }

    /// [`Self::write_bars`] for many instruments at once: the files are written in parallel
    /// and the catalog is updated in one transaction.
    ///
    /// If this fails, some segment files may be newer than the catalog; writing the same
    /// bars again puts that right.
    pub fn write_bars_batch(
        &self,
        kind: SegmentKind,
        series: &BTreeMap<InstrumentId, Vec<Bar>>,
    ) -> Result<(), VaultError> {
        let mut work = Vec::new();
        for (instrument, bars) in series {
            for (period, incoming) in partition_bars(instrument, kind, bars)? {
                work.push((instrument, period, incoming));
            }
        }
        if work.is_empty() {
            return Ok(());
        }
        let _writer = self.lock_writer()?;
        let queue = Mutex::new(work);
        // Nearly all the time goes into waiting for the disk to confirm each file.
        let results: Vec<Result<Vec<WrittenPeriod>, VaultError>> = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..16)
                .map(|_| {
                    scope.spawn(|| {
                        let mut files = Vec::new();
                        loop {
                            let next = queue
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .pop();
                            let Some((instrument, period, incoming)) = next else {
                                return Ok(files);
                            };
                            files.push(self.write_period(instrument, kind, period, incoming)?);
                        }
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|worker| {
                    worker.join().unwrap_or_else(|_| {
                        Err(VaultError::Io {
                            context: "write segments".to_string(),
                            message: "a writer thread panicked".to_string(),
                        })
                    })
                })
                .collect()
        });
        let mut files = Vec::new();
        for result in results {
            files.extend(result?);
        }
        self.catalog
            .upsert_segments(files.iter().map(|file| &file.meta))?;
        for file in &files {
            self.cleanup_superseded_legacy(file.legacy.as_ref(), &file.meta)?;
        }
        Ok(())
    }

    /// Merge `incoming` into one month's segment file. The caller holds the writer lock and
    /// updates the catalog.
    fn write_period(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
        period: String,
        incoming: Vec<Bar>,
    ) -> Result<WrittenPeriod, VaultError> {
        let instrument = &instrument.canonical();
        let rel_path = self.relative_segment_path(instrument, kind, &period)?;
        let abs_path = self.resolve_segment_path(&rel_path)?;
        let existed = abs_path.exists();
        let legacy = self.find_legacy_segment_path(instrument, kind, &period, &rel_path)?;

        // Merge idempotently with any legacy and/or current monthly segment. A daily series
        // has one bar per UTC day, so a bar stamped mid-session replaces nothing twice.
        let key = |bar: &Bar| series_key(kind, bar.open_ts_ns);
        let mut merged_map: BTreeMap<i64, Bar> = BTreeMap::new();
        if let Some((_, ref legacy_abs)) = legacy {
            for existing in read_bars_segment(legacy_abs, instrument)? {
                merged_map.insert(key(&existing), existing);
            }
        }
        if existed {
            for existing in read_bars_segment(&abs_path, instrument)? {
                merged_map.insert(key(&existing), existing);
            }
        }
        for bar in incoming {
            merged_map.insert(key(&bar), bar);
        }
        let merged = merged_map.into_values().collect();
        Ok(WrittenPeriod {
            meta: write_month(&abs_path, rel_path, instrument, kind, period, merged)?,
            path: abs_path,
            existed,
            legacy,
        })
    }

    /// Put `bars`, with prices as the files keep them, in the place of a whole series, all or nothing.
    /// `also` changes the catalog in the same step.
    ///
    /// The new files go into a folder of their own, so the old series stays whole until the catalog
    /// names the new one. A series changes between two folders, and what an interrupted call left in the
    /// other one is removed by the next.
    pub(crate) fn replace_series_stored(
        &self,
        _writer: &WriterLock<'_>,
        instrument: &InstrumentId,
        kind: SegmentKind,
        bars: &[Bar],
        also: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<(), VaultError>,
    ) -> Result<Vec<SegmentMeta>, VaultError> {
        let id = &instrument.canonical();
        let folder = format!(
            "segments/{}/{}/{}",
            sanitize_path_component(id.venue())?,
            sanitize_path_component(id.symbol())?,
            kind.as_str()
        );
        let mut folders = [folder.clone(), format!("{folder}-other")];
        let in_first = format!("{}/", folders[0]);
        let saved = self.catalog.list_segments(Some(id))?;
        if saved
            .iter()
            .any(|s| s.kind == kind && s.rel_path.starts_with(&in_first))
        {
            folders.reverse();
        }
        for folder in &folders {
            self.refuse_newer(folder)?;
        }
        let [new, old] = folders;
        self.remove_folder(&new)?;
        let written: Result<Vec<_>, VaultError> = partition_bars(instrument, kind, bars)?
            .into_iter()
            .map(|(period, month)| {
                let rel_path = format!("{new}/{period}.swv");
                let path = self.resolve_segment_path(&rel_path)?;
                write_month(&path, rel_path, id, kind, period, month)
            })
            .collect();
        let replaced = written.and_then(|written| {
            self.catalog.replace_series(id, kind, &written, also)?;
            Ok(written)
        });
        // Nothing reads the other folder now. If it cannot be removed, the next call tries again.
        let _ = self.remove_folder(if replaced.is_ok() { &old } else { &new });
        replaced
    }

    /// An error when a newer StockWise wrote one of the files in this folder, which must not be deleted.
    fn refuse_newer(&self, rel_path: &str) -> Result<(), VaultError> {
        let folder = self.root.join(rel_path);
        let io = |err: std::io::Error| VaultError::Io {
            context: format!("list {}", folder.display()),
            message: err.to_string(),
        };
        let entries = match std::fs::read_dir(&folder) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            entries => entries.map_err(io)?,
        };
        for entry in entries {
            // Any other fault is why the file gets replaced.
            if let Err(err @ VaultError::NewerSegment(_)) =
                verify_segment_file(&entry.map_err(io)?.path())
            {
                return Err(err);
            }
        }
        Ok(())
    }

    fn remove_folder(&self, rel_path: &str) -> Result<(), VaultError> {
        let path = self.root.join(rel_path);
        match fs::remove_dir_all(&path) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(VaultError::Io {
                context: format!("remove {}", path.display()),
                message: err.to_string(),
            }),
            _ => Ok(()),
        }
    }

    /// [`Self::read_bars`] of the series saved under exactly the name `stored`, with prices as the
    /// files keep them, without the months in `skip`.
    pub(crate) fn read_bars_stored_as(
        &self,
        stored: &InstrumentId,
        instrument: &InstrumentId,
        kind: SegmentKind,
        from_ts_ns: i64,
        to_ts_ns: i64,
        skip: &[Damaged],
    ) -> Result<Vec<Bar>, VaultError> {
        ensure_bar_kind(kind)?;
        if from_ts_ns > to_ts_ns {
            return Ok(Vec::new());
        }
        let segments = self
            .catalog
            .find_segments(stored, kind, from_ts_ns, to_ts_ns)?;
        let mut by_open_ts: BTreeMap<i64, Bar> = BTreeMap::new();
        for meta in segments {
            // A bar belongs to the month it opens in, though it can end in the next one.
            let elsewhere = month_range(&meta.period)
                .is_some_and(|(first, last)| last < from_ts_ns || first > to_ts_ns);
            if elsewhere || skip.iter().any(|d| d.period == meta.period) {
                continue;
            }
            let path = self.resolve_segment_path(&meta.rel_path)?;
            for bar in read_bars_segment(&path, instrument)? {
                if bar.open_ts_ns >= from_ts_ns && bar.open_ts_ns <= to_ts_ns {
                    by_open_ts.insert(bar.open_ts_ns, bar);
                }
            }
        }
        Ok(by_open_ts.into_values().collect())
    }

    /// [`Self::write_ticks`] with prices as the files keep them.
    pub(crate) fn write_ticks_stored(
        &self,
        _writer: &WriterLock<'_>,
        instrument: &InstrumentId,
        ticks: &[Tick],
    ) -> Result<Vec<SegmentMeta>, VaultError> {
        if ticks.is_empty() {
            return Ok(Vec::new());
        }

        let mut partitions: BTreeMap<String, Vec<Tick>> = BTreeMap::new();
        for tick in ticks {
            if &tick.instrument != instrument {
                return Err(VaultError::Types(TypesError::InstrumentMismatch {
                    expected: instrument.clone(),
                    actual: tick.instrument.clone(),
                }));
            }
            tick.validate_l1()?;
            let period = utc_period(tick.ts_ns)?;
            partitions.entry(period).or_default().push(tick.clone());
        }

        let instrument = &instrument.canonical();
        let mut written = Vec::with_capacity(partitions.len());
        let updated_at_ns = now_unix_ns();
        for (period, incoming) in partitions {
            let rel_path = self.relative_segment_path(instrument, SegmentKind::Ticks, &period)?;
            let abs_path = self.resolve_segment_path(&rel_path)?;
            let existed = abs_path.exists();
            let legacy =
                self.find_legacy_segment_path(instrument, SegmentKind::Ticks, &period, &rel_path)?;

            let mut merged = Vec::new();
            if let Some((_, ref legacy_abs)) = legacy {
                merged.extend(read_ticks_segment(legacy_abs, instrument)?);
            }
            if existed {
                merged.extend(read_ticks_segment(&abs_path, instrument)?);
            }
            merged.extend(incoming);
            fit_ticks(&mut merged)?;
            merged.sort_by_key(|t| {
                (
                    t.ts_ns,
                    t.last.as_decimal(),
                    t.size.as_decimal(),
                    t.bid.map(|p| p.as_decimal()),
                    t.ask.map(|p| p.as_decimal()),
                    t.session,
                )
            });
            merged.dedup();

            let (price_scale, qty_scale) = infer_ticks_scales(&merged)?;
            let (header, byte_len) =
                write_ticks_segment(&abs_path, price_scale, qty_scale, &merged)?;

            let min_ts_ns = merged.first().map(|t| t.ts_ns).unwrap_or(0);
            let max_ts_ns = merged.last().map(|t| t.ts_ns).unwrap_or(min_ts_ns);

            let meta = SegmentMeta {
                instrument: instrument.clone(),
                kind: SegmentKind::Ticks,
                period,
                rel_path,
                price_scale: header.price_scale,
                qty_scale: header.qty_scale,
                record_count: header.record_count,
                min_ts_ns,
                max_ts_ns,
                crc32: header.crc32,
                byte_len,
                updated_at_ns,
            };
            self.upsert_segment_with_recovery(&meta, &abs_path, existed)?;
            self.cleanup_superseded_legacy(legacy.as_ref(), &meta)?;
            written.push(meta);
        }
        Ok(written)
    }

    /// [`Self::read_ticks`] of the series saved under exactly the name `stored`, with prices as the
    /// files keep them.
    pub(crate) fn read_ticks_stored_as(
        &self,
        stored: &InstrumentId,
        instrument: &InstrumentId,
        from_ts_ns: i64,
        to_ts_ns: i64,
    ) -> Result<Vec<Tick>, VaultError> {
        if from_ts_ns > to_ts_ns {
            return Ok(Vec::new());
        }
        let segments =
            self.catalog
                .find_segments(stored, SegmentKind::Ticks, from_ts_ns, to_ts_ns)?;
        let mut ticks = Vec::new();
        for meta in segments {
            let path = self.resolve_segment_path(&meta.rel_path)?;
            for tick in read_ticks_segment(&path, instrument)? {
                if tick.ts_ns >= from_ts_ns && tick.ts_ns <= to_ts_ns {
                    ticks.push(tick);
                }
            }
        }
        ticks.sort_by_key(|t| {
            (
                t.ts_ns,
                t.last.as_decimal(),
                t.size.as_decimal(),
                t.bid.map(|p| p.as_decimal()),
                t.ask.map(|p| p.as_decimal()),
                t.session,
            )
        });
        Ok(ticks)
    }

    /// Time ranges already downloaded from the venue for a series.
    pub fn coverage(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
    ) -> Result<Vec<(i64, i64)>, VaultError> {
        self.catalog.coverage(&instrument.canonical(), kind)
    }

    /// Record a downloaded range; see [`Catalog::add_coverage`].
    pub fn add_coverage(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<(), VaultError> {
        let _writer = self.lock_writer()?;
        self.catalog
            .add_coverage(&instrument.canonical(), kind, from_ns, to_ns)
    }

    /// Time ranges whose dividends are known for a series.
    pub fn dividend_coverage(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
    ) -> Result<Vec<(i64, i64)>, VaultError> {
        self.catalog
            .dividend_coverage(&instrument.canonical(), kind)
    }

    /// [`Self::replace_dividends`] with amounts as the catalog keeps them.
    pub(crate) fn replace_dividends_stored(
        &self,
        _writer: &WriterLock<'_>,
        instrument: &InstrumentId,
        kind: SegmentKind,
        asked: (i64, i64),
        dividends: &[Dividend],
        known: (i64, i64),
    ) -> Result<(), VaultError> {
        self.catalog
            .replace_dividends(&instrument.canonical(), kind, asked, dividends, known)
    }

    /// Delete every stored bar of one series, with its coverage and dividends.
    pub fn remove_series(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
    ) -> Result<(), VaultError> {
        ensure_bar_kind(kind)?;
        let instrument = &instrument.canonical();
        let _writer = self.lock_writer()?;
        let segments: Vec<SegmentMeta> = self
            .catalog
            .list_segments(Some(instrument))?
            .into_iter()
            .filter(|s| s.kind == kind)
            .collect();
        self.catalog.delete_series(instrument, kind)?;
        for meta in segments {
            if self
                .catalog
                .is_rel_path_shared(&meta.rel_path, instrument, kind, &meta.period)?
            {
                continue;
            }
            let path = self.resolve_segment_path(&meta.rel_path)?;
            if let Err(err) = fs::remove_file(&path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                return Err(VaultError::Io {
                    context: format!("remove segment {}", path.display()),
                    message: err.to_string(),
                });
            }
        }
        Ok(())
    }

    /// List cataloged segments, optionally filtered by `InstrumentId`.
    pub fn list_segments(
        &self,
        filter: Option<&InstrumentId>,
    ) -> Result<Vec<SegmentMeta>, VaultError> {
        self.catalog
            .list_segments(filter.map(InstrumentId::canonical).as_ref())
    }

    /// Verify integrity (path safety, existence, exact length, header metadata match, and CRC32)
    /// for all cataloged segments matching `filter`.
    pub fn verify_all(
        &self,
        filter: Option<&InstrumentId>,
    ) -> Result<Vec<VerifyResult>, VaultError> {
        let segments = self.list_segments(filter)?;
        Ok(segments
            .into_iter()
            .map(|segment| {
                let res = self.verify_one(&segment);
                match res {
                    Ok(()) => VerifyResult {
                        segment,
                        ok: true,
                        error: None,
                        newer: false,
                    },
                    Err(err) => VerifyResult {
                        segment,
                        ok: false,
                        error: Some(err.to_string()),
                        newer: matches!(err, VaultError::NewerSegment(_)),
                    },
                }
            })
            .collect())
    }

    pub(crate) fn verify_one(&self, meta: &SegmentMeta) -> Result<(), VaultError> {
        let path = self.resolve_segment_path(&meta.rel_path)?;
        let (header, byte_len) = verify_segment_file(&path)?;
        fits_catalog(&header, byte_len, meta)
    }

    /// Writes read, merge and replace whole month files, so only one writer may run at
    /// a time, in this process (the mutex) or any other (the lock on `writer.lock`).
    pub(crate) fn lock_writer(&self) -> Result<WriterLock<'_>, VaultError> {
        let thread = self.write_lock.lock().map_err(|_| VaultError::Io {
            context: "lock vault writer".to_string(),
            message: "mutex poisoned".to_string(),
        })?;
        let path = self.root.join("writer.lock");
        let file = lock_file(&path).map_err(|err| VaultError::Io {
            context: format!("lock vault writer {}", path.display()),
            message: err.to_string(),
        })?;
        Ok(WriterLock {
            _file: file,
            _thread: thread,
        })
    }

    fn upsert_segment_with_recovery(
        &self,
        meta: &SegmentMeta,
        abs_path: &Path,
        existed: bool,
    ) -> Result<(), VaultError> {
        if let Err(err) = self.catalog.upsert_segment(meta) {
            let recovery = if !existed {
                match fs::remove_file(abs_path) {
                    Ok(()) => "removed newly written segment file".to_string(),
                    Err(rm_err) => format!(
                        "failed to remove orphaned segment file {}: {rm_err}",
                        abs_path.display()
                    ),
                }
            } else {
                format!(
                    "existing segment file {} was replaced on disk (crc32=0x{:08X}, records={}, bytes={}) before catalog update failed; retry write to reconcile catalog",
                    abs_path.display(),
                    meta.crc32,
                    meta.record_count,
                    meta.byte_len
                )
            };
            return Err(VaultError::Sqlite {
                context: format!(
                    "upsert_segment failed for {} after writing segment ({recovery})",
                    meta.rel_path
                ),
                message: err.to_string(),
            });
        }
        Ok(())
    }

    /// Export bars matching `[from_ts_ns, to_ts_ns]` as exact-decimal CSV.
    pub fn export_bars_csv(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
        from_ts_ns: i64,
        to_ts_ns: i64,
    ) -> Result<String, VaultError> {
        let bars = self.read_bars(instrument, kind, from_ts_ns, to_ts_ns)?;
        let mut out =
            String::from("instrument,open_ts_ns,close_ts_ns,open,high,low,close,volume\n");
        for bar in bars {
            let inst = escape_csv(&bar.instrument.to_string());
            out.push_str(&format!(
                "{inst},{},{},{},{},{},{},{}\n",
                bar.open_ts_ns,
                bar.close_ts_ns,
                bar.open.as_decimal(),
                bar.high.as_decimal(),
                bar.low.as_decimal(),
                bar.close.as_decimal(),
                bar.volume,
            ));
        }
        Ok(out)
    }

    /// Export bars matching `[from_ts_ns, to_ts_ns]` as pretty-printed JSON.
    pub fn export_bars_json(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
        from_ts_ns: i64,
        to_ts_ns: i64,
    ) -> Result<String, VaultError> {
        let bars = self.read_bars(instrument, kind, from_ts_ns, to_ts_ns)?;
        serde_json::to_string_pretty(&bars).map_err(|err| VaultError::Json {
            context: format!("export bars JSON for {instrument}"),
            message: err.to_string(),
        })
    }

    pub(crate) fn relative_segment_path(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
        period: &str,
    ) -> Result<String, VaultError> {
        let venue = sanitize_path_component(instrument.venue())?;
        let symbol = sanitize_path_component(instrument.symbol())?;
        let period = sanitize_path_component(period)?;
        Ok(format!(
            "segments/{venue}/{symbol}/{}/{period}.swv",
            kind.as_str()
        ))
    }

    /// Discover `.swv` segment files under `segments/` that are not indexed in `catalog.db`.
    ///
    /// Supports crash recovery when a writer terminates after atomically renaming a `.swv`
    /// segment into place but before committing its catalog row. Temporary `*.tmp` files are
    /// ignored. Returned vault-relative POSIX paths are sorted for determinism.
    pub fn find_orphan_segments(&self) -> Result<Vec<String>, VaultError> {
        let indexed: BTreeSet<String> = self
            .catalog
            .list_segments(None)?
            .into_iter()
            .map(|m| m.rel_path)
            .collect();
        let mut found = Vec::new();
        collect_swv_rel_paths(&self.root, &self.segments_dir, &mut found)?;
        found.retain(|rel| !indexed.contains(rel));
        found.sort();
        Ok(found)
    }

    /// Verify and re-index any unindexed `.swv` segment files under `segments/` into `catalog.db`.
    ///
    /// Recovers segments left on disk after a hard crash between atomic rename and catalog
    /// commit. Each orphan path must match `segments/<venue>/<symbol>/<kind>/<period>.swv` with
    /// percent-encoded components produced by [`sanitize_path_component`].
    pub fn recover_orphans(&self) -> Result<Vec<SegmentMeta>, VaultError> {
        let _writer = self.lock_writer()?;
        let orphans = self.find_orphan_segments()?;
        let updated_at_ns = now_unix_ns();
        let mut recovered = Vec::with_capacity(orphans.len());

        for rel_path in orphans {
            let abs_path = self.resolve_segment_path(&rel_path)?;
            let (instrument, kind, period) = parse_segment_rel_path(&rel_path)?;
            let (header, byte_len) = verify_segment_file(&abs_path)?;
            if header.kind != kind {
                return Err(VaultError::UnexpectedSegmentKind {
                    expected: kind,
                    actual: header.kind,
                });
            }
            let (min_ts_ns, max_ts_ns) = match kind {
                SegmentKind::Bars1m | SegmentKind::Bars1d => {
                    let bars = read_bars_segment(&abs_path, &instrument)?;
                    let min_ts = bars.iter().map(|b| b.open_ts_ns).min().unwrap_or(0);
                    let max_ts = bars.iter().map(|b| b.close_ts_ns).max().unwrap_or(min_ts);
                    (min_ts, max_ts)
                }
                SegmentKind::Ticks => {
                    let ticks = read_ticks_segment(&abs_path, &instrument)?;
                    let min_ts = ticks.iter().map(|t| t.ts_ns).min().unwrap_or(0);
                    let max_ts = ticks.iter().map(|t| t.ts_ns).max().unwrap_or(min_ts);
                    (min_ts, max_ts)
                }
                SegmentKind::BookL2 => {
                    let (_, records) = read_book_l2_segment(&abs_path)?;
                    let min_ts = records.iter().map(|r| r.ts_ns).min().unwrap_or(0);
                    let max_ts = records.iter().map(|r| r.ts_ns).max().unwrap_or(min_ts);
                    (min_ts, max_ts)
                }
            };
            let meta = SegmentMeta {
                instrument,
                kind,
                period,
                rel_path,
                price_scale: header.price_scale,
                qty_scale: header.qty_scale,
                record_count: header.record_count,
                min_ts_ns,
                max_ts_ns,
                crc32: header.crc32,
                byte_len,
                updated_at_ns,
            };
            self.catalog.upsert_segment(&meta)?;
            recovered.push(meta);
        }
        Ok(recovered)
    }

    fn find_legacy_segment_path(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
        period: &str,
        current_rel_path: &str,
    ) -> Result<Option<(String, PathBuf)>, VaultError> {
        let Some(prev) = self.catalog.get_segment(instrument, kind, period)? else {
            return Ok(None);
        };
        if prev.rel_path == current_rel_path {
            return Ok(None);
        }
        let abs = self.resolve_segment_path(&prev.rel_path)?;
        if abs.exists() {
            Ok(Some((prev.rel_path, abs)))
        } else {
            Ok(None)
        }
    }

    fn cleanup_superseded_legacy(
        &self,
        legacy: Option<&(String, PathBuf)>,
        meta: &SegmentMeta,
    ) -> Result<(), VaultError> {
        let Some((legacy_rel, legacy_abs)) = legacy else {
            return Ok(());
        };
        // Avoid removing a legacy file still referenced by another catalog row (e.g. a pre-fix
        // sanitizer collision).
        let shared = self.catalog.is_rel_path_shared(
            legacy_rel,
            &meta.instrument,
            meta.kind,
            &meta.period,
        )?;
        if !shared {
            let _ = fs::remove_file(legacy_abs);
        }
        Ok(())
    }

    fn resolve_segment_path(&self, rel_path: &str) -> Result<PathBuf, VaultError> {
        resolve_segment_path(&self.root, rel_path)
    }
}

pub(crate) fn resolve_segment_path(root: &Path, rel_path: &str) -> Result<PathBuf, VaultError> {
    let segments_dir = root.join("segments");
    let rel = Path::new(rel_path);
    if rel.is_absolute() {
        return Err(VaultError::InvalidPath {
            path: rel_path.to_string(),
        });
    }
    let mut components = rel.components();
    let first = components.next();
    if first != Some(Component::Normal("segments".as_ref())) {
        return Err(VaultError::InvalidPath {
            path: rel_path.to_string(),
        });
    }
    let mut resolved = segments_dir.clone();
    let mut count = 0_usize;
    for comp in components {
        match comp {
            Component::Normal(part) => {
                let s = part.to_string_lossy();
                if s.contains("..") || s.contains('/') || s.contains('\\') {
                    return Err(VaultError::InvalidPath {
                        path: rel_path.to_string(),
                    });
                }
                resolved.push(part);
                count += 1;
            }
            _ => {
                return Err(VaultError::InvalidPath {
                    path: rel_path.to_string(),
                });
            }
        }
    }
    if count != 4 || !resolved.starts_with(&segments_dir) {
        return Err(VaultError::InvalidPath {
            path: rel_path.to_string(),
        });
    }
    Ok(resolved)
}

fn collect_swv_rel_paths(root: &Path, dir: &Path, out: &mut Vec<String>) -> Result<(), VaultError> {
    let entries = fs::read_dir(dir).map_err(|err| VaultError::Io {
        context: format!("read vault dir {}", dir.display()),
        message: err.to_string(),
    })?;
    for entry in entries {
        let entry = entry.map_err(|err| VaultError::Io {
            context: format!("read dir entry in {}", dir.display()),
            message: err.to_string(),
        })?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|err| VaultError::Io {
            context: format!("stat dir entry {}", path.display()),
            message: err.to_string(),
        })?;
        if file_type.is_dir() {
            collect_swv_rel_paths(root, &path, out)?;
        } else if file_type.is_file() && path.extension().and_then(|e| e.to_str()) == Some("swv") {
            let rel = path
                .strip_prefix(root)
                .map_err(|_| VaultError::InvalidPath {
                    path: path.display().to_string(),
                })?;
            let mut parts = Vec::new();
            for comp in rel.components() {
                let s = comp
                    .as_os_str()
                    .to_str()
                    .ok_or_else(|| VaultError::InvalidPath {
                        path: rel.display().to_string(),
                    })?;
                parts.push(s);
            }
            out.push(parts.join("/"));
        }
    }
    Ok(())
}

fn parse_segment_rel_path(
    rel_path: &str,
) -> Result<(InstrumentId, SegmentKind, String), VaultError> {
    let parts: Vec<&str> = rel_path.split('/').collect();
    if parts.len() != 5 || parts[0] != "segments" {
        return Err(VaultError::InvalidPath {
            path: rel_path.to_string(),
        });
    }
    let venue = decode_path_component(parts[1])?;
    let symbol = decode_path_component(parts[2])?;
    let kind: SegmentKind = parts[3].parse()?;
    let file_stem = parts[4]
        .strip_suffix(".swv")
        .ok_or_else(|| VaultError::InvalidPath {
            path: rel_path.to_string(),
        })?;
    let period = decode_path_component(file_stem)?;
    let instrument = InstrumentId::try_new(&venue, &symbol)?;
    Ok((instrument, kind, period))
}

fn decode_path_component(encoded: &str) -> Result<String, VaultError> {
    let bytes = encoded.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(VaultError::InvalidPath {
                    path: encoded.to_string(),
                });
            }
            let hi = hex_nibble(bytes[i + 1]).ok_or_else(|| VaultError::InvalidPath {
                path: encoded.to_string(),
            })?;
            let lo = hex_nibble(bytes[i + 2]).ok_or_else(|| VaultError::InvalidPath {
                path: encoded.to_string(),
            })?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| VaultError::InvalidPath {
        path: encoded.to_string(),
    })
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'A'..=b'F' => Some(b - b'A' + 10),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

/// Injectively encode an arbitrary venue/symbol/period string into a single traversal-safe
/// path component.
///
/// Unreserved bytes `[A-Za-z0-9_-]` and interior single `.` characters are kept verbatim.
/// All other bytes (including `/`, `\`, `%`, whitespace, and non-ASCII bytes) and any leading,
/// trailing, or consecutive `.` bytes are percent-encoded as uppercase `%XX`. Because `%` is
/// always encoded as `%25`, distinct inputs never collide on the same segment path and the
/// output can never traverse parent directories.
pub fn sanitize_path_component(raw: &str) -> Result<String, VaultError> {
    if raw.trim().is_empty() {
        return Err(VaultError::InvalidPath {
            path: raw.to_string(),
        });
    }
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let bytes = raw.as_bytes();
    let mut encoded = String::with_capacity(bytes.len());
    for (i, &b) in bytes.iter().enumerate() {
        let is_safe_dot = b == b'.'
            && i > 0
            && i + 1 < bytes.len()
            && bytes[i - 1] != b'.'
            && bytes[i + 1] != b'.';
        if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || is_safe_dot {
            encoded.push(b as char);
        } else {
            encoded.push('%');
            encoded.push(HEX[usize::from(b >> 4)] as char);
            encoded.push(HEX[usize::from(b & 0x0F)] as char);
        }
    }
    Ok(encoded)
}

/// Detect gaps between consecutive bar `open_ts_ns` timestamps exceeding `expected_step_ns`.
///
/// Returns half-open missing intervals `(gap_start_ns, gap_end_ns)` where
/// `gap_start_ns = prev_open_ts_ns + expected_step_ns` and `gap_end_ns = next_open_ts_ns`.
#[must_use]
pub fn detect_bar_gaps(bars: &[Bar], expected_step_ns: i64) -> Vec<(i64, i64)> {
    if expected_step_ns <= 0 || bars.len() < 2 {
        return Vec::new();
    }
    let mut timestamps: Vec<i64> = bars.iter().map(|b| b.open_ts_ns).collect();
    timestamps.sort_unstable();
    let mut gaps = Vec::new();
    let mut prev = timestamps[0];
    for &ts in &timestamps[1..] {
        if ts <= prev {
            continue;
        }
        let delta = i128::from(ts) - i128::from(prev);
        if delta > i128::from(expected_step_ns) {
            let start = prev.saturating_add(expected_step_ns);
            gaps.push((start, ts));
        }
        prev = ts;
    }
    gaps
}

struct HeapItem {
    open_ts_ns: i64,
    venue: String,
    symbol: String,
    stream_idx: usize,
    item_idx: usize,
    bar: Bar,
}

impl PartialEq for HeapItem {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl Eq for HeapItem {}

impl HeapItem {
    fn key(&self) -> (i64, &str, &str, usize, usize) {
        (
            self.open_ts_ns,
            self.venue.as_str(),
            self.symbol.as_str(),
            self.stream_idx,
            self.item_idx,
        )
    }
}

impl PartialOrd for HeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapItem {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reverse order so std::collections::BinaryHeap acts as a min-heap.
        other.key().cmp(&self.key())
    }
}

/// Deterministically k-way merge multiple bar streams ordered by
/// `(open_ts_ns, instrument, stream_idx, item_idx)` using a [`BinaryHeap`].
#[must_use]
pub fn merge_bar_streams(streams: Vec<Vec<Bar>>) -> Vec<Bar> {
    let total: usize = streams.iter().map(Vec::len).sum();
    let mut iterators: Vec<std::vec::IntoIter<Bar>> = streams
        .into_iter()
        .map(|mut stream| {
            stream.sort_by(|a, b| {
                a.open_ts_ns
                    .cmp(&b.open_ts_ns)
                    .then_with(|| a.instrument.cmp(&b.instrument))
            });
            stream.into_iter()
        })
        .collect();

    let mut heap = BinaryHeap::with_capacity(iterators.len());
    for (stream_idx, iter) in iterators.iter_mut().enumerate() {
        if let Some(bar) = iter.next() {
            heap.push(HeapItem {
                open_ts_ns: bar.open_ts_ns,
                venue: bar.instrument.venue().to_string(),
                symbol: bar.instrument.symbol().to_string(),
                stream_idx,
                item_idx: 0,
                bar,
            });
        }
    }

    let mut merged = Vec::with_capacity(total);
    while let Some(item) = heap.pop() {
        let stream_idx = item.stream_idx;
        let next_idx = item.item_idx + 1;
        merged.push(item.bar);
        if let Some(next_bar) = iterators[stream_idx].next() {
            heap.push(HeapItem {
                open_ts_ns: next_bar.open_ts_ns,
                venue: next_bar.instrument.venue().to_string(),
                symbol: next_bar.instrument.symbol().to_string(),
                stream_idx,
                item_idx: next_idx,
                bar: next_bar,
            });
        }
    }
    merged
}

fn utc_period(ts_ns: i64) -> Result<String, VaultError> {
    let secs = ts_ns.div_euclid(NANOS_PER_SEC);
    let nanos = u32::try_from(ts_ns.rem_euclid(NANOS_PER_SEC))
        .map_err(|_| VaultError::InvalidTimestamp(ts_ns))?;
    let dt = DateTime::from_timestamp(secs, nanos).ok_or(VaultError::InvalidTimestamp(ts_ns))?;
    Ok(format!("{:04}-{:02}", dt.year(), dt.month()))
}

pub(crate) fn now_unix_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_nanos()).ok())
        .unwrap_or(0)
}

fn escape_csv(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

/// Whether what a file says about itself is what the catalog says about it. Reads nothing.
pub(crate) fn fits_catalog(
    header: &SwvHeader,
    byte_len: u64,
    meta: &SegmentMeta,
) -> Result<(), VaultError> {
    if header.kind != meta.kind {
        return Err(VaultError::UnexpectedSegmentKind {
            expected: meta.kind,
            actual: header.kind,
        });
    }
    if header.price_scale != meta.price_scale {
        return Err(VaultError::ScaleMismatch {
            field: "price_scale",
            expected: meta.price_scale,
            actual: header.price_scale,
        });
    }
    if header.qty_scale != meta.qty_scale {
        return Err(VaultError::ScaleMismatch {
            field: "qty_scale",
            expected: meta.qty_scale,
            actual: header.qty_scale,
        });
    }
    if header.crc32 != meta.crc32 {
        return Err(VaultError::CrcMismatch {
            expected: meta.crc32,
            actual: header.crc32,
        });
    }
    if header.record_count != meta.record_count || byte_len != meta.byte_len {
        return Err(VaultError::PayloadLengthMismatch {
            expected: meta.byte_len,
            actual: byte_len,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SWV_HEADER_LEN;
    use chrono::NaiveDate;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
    use stockwise_types::{Price, Qty, SessionState};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_vault_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = TEST_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        std::env::temp_dir().join(format!(
            "stockwise-vault-api-{label}-{}-{nanos}-{seq}",
            std::process::id()
        ))
    }

    fn ts_utc(year: i32, month: u32, day: u32, hour: u32, min: u32) -> i64 {
        let dt = NaiveDate::from_ymd_opt(year, month, day)
            .unwrap()
            .and_hms_opt(hour, min, 0)
            .unwrap()
            .and_utc();
        dt.timestamp_nanos_opt().unwrap()
    }

    fn make_bar(id: &InstrumentId, open_ts_ns: i64, step_ns: i64, open: Decimal) -> Bar {
        Bar {
            instrument: id.clone(),
            open_ts_ns,
            close_ts_ns: open_ts_ns + step_ns,
            open: Price::try_new(open).unwrap(),
            high: Price::try_new(open + dec!(5)).unwrap(),
            low: Price::try_new(open - dec!(2)).unwrap(),
            close: Price::try_new(open + dec!(1.5)).unwrap(),
            volume: dec!(100.25),
        }
    }

    #[test]
    fn sanitize_path_component_blocks_traversal_and_preserves_safe_names() {
        assert_eq!(sanitize_path_component("BINANCE").unwrap(), "BINANCE");
        assert_eq!(sanitize_path_component("BRK.B").unwrap(), "BRK.B");
        assert_eq!(sanitize_path_component("BTC-USD").unwrap(), "BTC-USD");

        for bad in ["../etc/passwd", "..\\windows\\system32", "foo/bar", "a..b"] {
            let cleaned = sanitize_path_component(bad).unwrap();
            assert!(!cleaned.contains('/'));
            assert!(!cleaned.contains('\\'));
            assert!(!cleaned.contains(".."));
            assert_ne!(cleaned, ".");
        }
        assert!(sanitize_path_component("").is_err());
        assert!(sanitize_path_component("   ").is_err());

        let root = temp_vault_dir("traversal");
        let vault = Vault::open(&root).unwrap();
        let hostile = InstrumentId::try_new("../evil", "foo/bar\\baz").unwrap();
        let t = ts_utc(2026, 3, 1, 9, 30);
        let bars = vec![make_bar(&hostile, t, 60 * NANOS_PER_SEC, dec!(100))];
        let metas = vault
            .write_bars(&hostile, SegmentKind::Bars1m, &bars)
            .unwrap();
        assert_eq!(metas.len(), 1);
        assert!(metas[0].rel_path.starts_with("segments/"));
        assert!(!metas[0].rel_path.contains(".."));
        assert!(vault.resolve_segment_path("../../etc/passwd").is_err());
        assert!(vault.resolve_segment_path("/etc/passwd").is_err());
        assert_eq!(
            vault
                .read_bars(&hostile, SegmentKind::Bars1m, t, t)
                .unwrap(),
            bars
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn multi_month_partitioning_merge_verify_and_csv_json_export() {
        let root = temp_vault_dir("multi");
        let vault = Vault::open(&root).unwrap();
        let btc: InstrumentId = "BINANCE:BTCUSDT".parse().unwrap();
        let step = 60 * NANOS_PER_SEC;

        let t_jan = ts_utc(2026, 1, 31, 23, 59);
        let t_feb_1 = ts_utc(2026, 2, 1, 0, 0);
        let t_feb_2 = ts_utc(2026, 2, 1, 0, 1);

        let batch1 = vec![
            make_bar(&btc, t_jan, step, dec!(60000.50)),
            make_bar(&btc, t_feb_1, step, dec!(60100.25)),
        ];
        let metas = vault
            .write_bars(&btc, SegmentKind::Bars1m, &batch1)
            .unwrap();
        assert_eq!(metas.len(), 2);
        assert_eq!(metas[0].period, "2026-01");
        assert_eq!(metas[1].period, "2026-02");

        // Incremental write into February merges and replaces duplicate timestamp
        let batch2 = vec![
            make_bar(&btc, t_feb_1, step, dec!(60150.75)),
            make_bar(&btc, t_feb_2, step, dec!(60200.00)),
        ];
        vault
            .write_bars(&btc, SegmentKind::Bars1m, &batch2)
            .unwrap();

        let all = vault
            .read_bars(&btc, SegmentKind::Bars1m, t_jan, t_feb_2)
            .unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[1].open.as_decimal(), dec!(60150.75));
        assert_eq!(vault.list_segments(Some(&btc)).unwrap().len(), 2);

        // Verify passes initially
        let report = vault.verify_all(Some(&btc)).unwrap();
        assert_eq!(report.len(), 2);
        assert!(report.iter().all(|r| r.ok && r.error.is_none()));

        // CSV & JSON exports preserve exact Decimal strings
        let csv = vault
            .export_bars_csv(&btc, SegmentKind::Bars1m, t_jan, t_feb_2)
            .unwrap();
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(
            lines[0],
            "instrument,open_ts_ns,close_ts_ns,open,high,low,close,volume"
        );
        assert!(lines[2].contains("60150.75"));

        let json = vault
            .export_bars_json(&btc, SegmentKind::Bars1m, t_jan, t_feb_2)
            .unwrap();
        let parsed: Vec<Bar> = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, all);

        // Corrupt February file and verify_all reports failure
        let feb_path = root.join(&metas[1].rel_path);
        let mut raw = fs::read(&feb_path).unwrap();
        raw[SWV_HEADER_LEN + 8] ^= 0x80;
        fs::write(&feb_path, &raw).unwrap();
        let bad_report = vault.verify_all(Some(&btc)).unwrap();
        assert_eq!(bad_report.iter().filter(|r| !r.ok).count(), 1);
        assert!(bad_report.iter().any(|r| r.error.is_some()));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ticks_roundtrip_across_months() {
        let root = temp_vault_dir("ticks");
        let vault = Vault::open(&root).unwrap();
        let eth: InstrumentId = "BINANCE:ETHUSDT".parse().unwrap();
        let t1 = ts_utc(2026, 4, 30, 23, 59);
        let t2 = ts_utc(2026, 5, 1, 0, 0);

        let ticks = vec![
            Tick {
                instrument: eth.clone(),
                ts_ns: t2,
                last: Price::try_new(dec!(3200.12)).unwrap(),
                size: Qty::new(dec!(1.5)),
                bid: Some(Price::try_new(dec!(3200.10)).unwrap()),
                ask: None,
                session: SessionState::Regular,
            },
            Tick {
                instrument: eth.clone(),
                ts_ns: t1,
                last: Price::try_new(dec!(3199.99)).unwrap(),
                size: Qty::new(dec!(0.25)),
                bid: Some(Price::try_new(dec!(3199.90)).unwrap()),
                ask: Some(Price::try_new(dec!(3200.00)).unwrap()),
                session: SessionState::Regular,
            },
        ];

        let metas = vault.write_ticks(&eth, &ticks).unwrap();
        assert_eq!(metas.len(), 2);
        let read_back = vault.read_ticks(&eth, t1, t2).unwrap();
        assert_eq!(read_back.len(), 2);
        assert_eq!(read_back[0].ts_ns, t1);
        assert_eq!(read_back[1].ts_ns, t2);
        assert_eq!(read_back[1].ask, None);
        assert!(vault.verify_all(Some(&eth)).unwrap().iter().all(|r| r.ok));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn detect_bar_gaps_and_kway_merge_are_deterministic() {
        let aapl: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let msft: InstrumentId = "ALPACA:MSFT".parse().unwrap();
        let step = 60 * NANOS_PER_SEC;

        let bars_with_gaps = vec![
            make_bar(&aapl, 0, step, dec!(100)),
            make_bar(&aapl, step, step, dec!(101)),
            // missing 2*step and 3*step
            make_bar(&aapl, 4 * step, step, dec!(102)),
            make_bar(&aapl, 4 * step, step, dec!(102)), // duplicate ignored
            // missing 5*step
            make_bar(&aapl, 6 * step, step, dec!(103)),
        ];
        assert_eq!(
            detect_bar_gaps(&bars_with_gaps, step),
            vec![(2 * step, 4 * step), (5 * step, 6 * step)]
        );
        assert!(detect_bar_gaps(&bars_with_gaps, 0).is_empty());

        let s1 = vec![
            make_bar(&msft, 2 * step, step, dec!(400)),
            make_bar(&msft, 0, step, dec!(399)),
        ];
        let s2 = vec![
            make_bar(&aapl, 0, step, dec!(190)),
            make_bar(&aapl, step, step, dec!(191)),
        ];
        let merged = merge_bar_streams(vec![s1, s2]);
        let keys: Vec<(i64, String)> = merged
            .iter()
            .map(|b| (b.open_ts_ns, b.instrument.to_string()))
            .collect();
        assert_eq!(
            keys,
            vec![
                (0, "ALPACA:AAPL".to_string()),
                (0, "ALPACA:MSFT".to_string()),
                (step, "ALPACA:AAPL".to_string()),
                (2 * step, "ALPACA:MSFT".to_string()),
            ]
        );
    }

    #[test]
    fn sanitize_path_component_is_injective_and_isolates_colliding_symbols() {
        assert_eq!(sanitize_path_component("BTC/USD").unwrap(), "BTC%2FUSD");
        assert_eq!(sanitize_path_component("BTC_USD").unwrap(), "BTC_USD");
        assert_eq!(sanitize_path_component("BTC%2FUSD").unwrap(), "BTC%252FUSD");
        assert_eq!(sanitize_path_component("a..b").unwrap(), "a%2E%2Eb");
        assert_eq!(sanitize_path_component(".").unwrap(), "%2E");
        assert_eq!(sanitize_path_component("..").unwrap(), "%2E%2E");

        let root = temp_vault_dir("injective");
        let vault = Vault::open(&root).unwrap();
        let slash_id = InstrumentId::try_new("COINBASE", "BTC/USD").unwrap();
        let under_id = InstrumentId::try_new("COINBASE", "BTC_USD").unwrap();
        let t = ts_utc(2026, 6, 1, 10, 0);
        let step = 60 * NANOS_PER_SEC;

        let slash_bars = vec![make_bar(&slash_id, t, step, dec!(70000.00))];
        let under_bars = vec![make_bar(&under_id, t, step, dec!(71000.00))];
        let m1 = vault
            .write_bars(&slash_id, SegmentKind::Bars1m, &slash_bars)
            .unwrap();
        let m2 = vault
            .write_bars(&under_id, SegmentKind::Bars1m, &under_bars)
            .unwrap();
        assert_ne!(m1[0].rel_path, m2[0].rel_path);
        assert_eq!(
            vault
                .read_bars(&slash_id, SegmentKind::Bars1m, t, t)
                .unwrap(),
            slash_bars
        );
        assert_eq!(
            vault
                .read_bars(&under_id, SegmentKind::Bars1m, t, t)
                .unwrap(),
            under_bars
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn verify_one_detects_price_and_qty_scale_tampering_and_keeps_per_month_scales() {
        let root = temp_vault_dir("scale-verify");
        let vault = Vault::open(&root).unwrap();
        let btc: InstrumentId = "BINANCE:BTCUSDT".parse().unwrap();
        let step = 60 * NANOS_PER_SEC;

        // January uses price_scale=2, qty_scale=2; February uses price_scale=3, qty_scale=4
        let t_jan = ts_utc(2026, 1, 15, 12, 0);
        let t_feb = ts_utc(2026, 2, 15, 12, 0);
        let jan_bar = Bar {
            instrument: btc.clone(),
            open_ts_ns: t_jan,
            close_ts_ns: t_jan + step,
            open: Price::try_new(dec!(100.12)).unwrap(),
            high: Price::try_new(dec!(105.00)).unwrap(),
            low: Price::try_new(dec!(99.00)).unwrap(),
            close: Price::try_new(dec!(101.50)).unwrap(),
            volume: dec!(10.25),
        };
        let feb_bar = Bar {
            instrument: btc.clone(),
            open_ts_ns: t_feb,
            close_ts_ns: t_feb + step,
            open: Price::try_new(dec!(100.125)).unwrap(),
            high: Price::try_new(dec!(105.000)).unwrap(),
            low: Price::try_new(dec!(99.000)).unwrap(),
            close: Price::try_new(dec!(101.500)).unwrap(),
            volume: dec!(10.1234),
        };
        let metas = vault
            .write_bars(&btc, SegmentKind::Bars1m, &[jan_bar, feb_bar])
            .unwrap();
        assert_eq!((metas[0].price_scale, metas[0].qty_scale), (2, 2));
        assert_eq!((metas[1].price_scale, metas[1].qty_scale), (3, 4));
        assert!(vault.verify_all(Some(&btc)).unwrap().iter().all(|r| r.ok));

        // Tamper header price_scale on January (payload & CRC32 still valid!)
        let jan_path = root.join(&metas[0].rel_path);
        let orig = fs::read(&jan_path).unwrap();
        let mut bad_price = orig.clone();
        bad_price[5] = 4;
        fs::write(&jan_path, &bad_price).unwrap();
        let r_price = vault.verify_all(Some(&btc)).unwrap();
        let jan_res = r_price
            .iter()
            .find(|r| r.segment.period == "2026-01")
            .unwrap();
        assert!(!jan_res.ok);
        assert!(
            jan_res
                .error
                .as_deref()
                .unwrap()
                .contains("price_scale scale mismatch")
        );

        // Tamper header qty_scale on January
        let mut bad_qty = orig;
        bad_qty[6] = 5;
        fs::write(&jan_path, &bad_qty).unwrap();
        let r_qty = vault.verify_all(Some(&btc)).unwrap();
        let jan_res = r_qty
            .iter()
            .find(|r| r.segment.period == "2026-01")
            .unwrap();
        assert!(!jan_res.ok);
        assert!(
            jan_res
                .error
                .as_deref()
                .unwrap()
                .contains("qty_scale scale mismatch")
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn verify_all_propagates_catalog_errors_and_write_bars_cleans_orphan_on_failure() {
        let root = temp_vault_dir("cat-err");
        let vault = Vault::open(&root).unwrap();
        let id: InstrumentId = "ALPACA:NVDA".parse().unwrap();
        let t = ts_utc(2026, 7, 1, 9, 30);
        let bar = make_bar(&id, t, 60 * NANOS_PER_SEC, dec!(120.50));

        // First test post-write upsert failure via a BEFORE INSERT trigger so orphan cleanup runs
        let conn = rusqlite::Connection::open(root.join("catalog.db")).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_segment_insert
             BEFORE INSERT ON segments
             BEGIN
                 SELECT RAISE(ABORT, 'simulated upsert failure');
             END;",
        )
        .unwrap();
        drop(conn);

        let err = vault
            .write_bars(&id, SegmentKind::Bars1m, std::slice::from_ref(&bar))
            .unwrap_err();
        assert!(matches!(err, VaultError::Sqlite { .. }));
        assert!(
            err.to_string()
                .contains("removed newly written segment file")
        );

        let expected_file = root
            .join("segments")
            .join("ALPACA")
            .join("NVDA")
            .join("bars_1m")
            .join("2026-07.swv");
        assert!(!expected_file.exists());

        // Break catalog schema via a separate SQLite connection
        let conn = rusqlite::Connection::open(root.join("catalog.db")).unwrap();
        conn.execute_batch("DROP TABLE segments;").unwrap();
        drop(conn);

        assert!(matches!(
            vault.verify_all(None),
            Err(VaultError::Sqlite { .. })
        ));
        assert!(matches!(
            vault.write_bars(&id, SegmentKind::Bars1m, &[bar]),
            Err(VaultError::Sqlite { .. })
        ));
        assert!(!expected_file.exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn vault_ticks_preserve_distinct_sessions_at_same_timestamp() {
        let root = temp_vault_dir("tick-sessions");
        let vault = Vault::open(&root).unwrap();
        let id: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let t = ts_utc(2026, 8, 3, 9, 30);
        let ticks = vec![
            Tick {
                instrument: id.clone(),
                ts_ns: t,
                last: Price::try_new(dec!(200.00)).unwrap(),
                size: Qty::new(dec!(10)),
                bid: Some(Price::try_new(dec!(199.95)).unwrap()),
                ask: Some(Price::try_new(dec!(200.05)).unwrap()),
                session: SessionState::PreMarket,
            },
            Tick {
                instrument: id.clone(),
                ts_ns: t,
                last: Price::try_new(dec!(200.00)).unwrap(),
                size: Qty::new(dec!(10)),
                bid: Some(Price::try_new(dec!(199.95)).unwrap()),
                ask: Some(Price::try_new(dec!(200.05)).unwrap()),
                session: SessionState::Regular,
            },
            Tick {
                instrument: id.clone(),
                ts_ns: t + 1,
                last: Price::try_new(dec!(200.10)).unwrap(),
                size: Qty::new(dec!(5)),
                bid: None,
                ask: None,
                session: SessionState::PostMarket,
            },
            Tick {
                instrument: id.clone(),
                ts_ns: t + 2,
                last: Price::try_new(dec!(200.10)).unwrap(),
                size: Qty::new(dec!(0)),
                bid: None,
                ask: None,
                session: SessionState::Closed,
            },
        ];
        vault.write_ticks(&id, &ticks).unwrap();
        let read_back = vault.read_ticks(&id, t, t + 2).unwrap();
        assert_eq!(read_back, ticks);
        assert!(vault.verify_all(Some(&id)).unwrap().iter().all(|r| r.ok));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn vault_serializes_concurrent_write_bars_without_losing_updates() {
        let root = temp_vault_dir("concurrent");
        let vault = Vault::open(&root).unwrap();
        let id: InstrumentId = "BINANCE:SOLUSDT".parse().unwrap();
        let step = 60 * NANOS_PER_SEC;
        let base = ts_utc(2026, 9, 1, 0, 0);

        std::thread::scope(|s| {
            for thread_idx in 0..4_i64 {
                let v = &vault;
                let inst = &id;
                s.spawn(move || {
                    for offset in 0..5_i64 {
                        let ts = base + (thread_idx * 5 + offset) * step;
                        let bar = make_bar(inst, ts, step, dec!(150) + Decimal::from(offset));
                        v.write_bars(inst, SegmentKind::Bars1m, &[bar]).unwrap();
                    }
                });
            }
        });

        let read_back = vault
            .read_bars(&id, SegmentKind::Bars1m, base, base + 25 * step)
            .unwrap();
        assert_eq!(read_back.len(), 20);
        assert!(vault.verify_all(Some(&id)).unwrap().iter().all(|r| r.ok));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn write_bars_and_ticks_merge_and_retire_legacy_rel_path() {
        let root = temp_vault_dir("legacy-rel-path");
        let vault = Vault::open(&root).unwrap();
        let id = InstrumentId::try_new("COINBASE", "BTC/USD").unwrap();
        let step = 60 * NANOS_PER_SEC;
        let t1 = ts_utc(2026, 6, 1, 10, 0);
        let t2 = ts_utc(2026, 6, 1, 10, 1);

        // Seed legacy unencoded bar segment + catalog entry
        let legacy_bar = make_bar(&id, t1, step, dec!(70000.00));
        let legacy_bar_rel = "segments/COINBASE/BTC_USD_LEGACY/bars_1m/2026-06.swv";
        let legacy_bar_abs = root.join(legacy_bar_rel);
        let (bar_hdr, bar_len) = write_bars_segment(
            &legacy_bar_abs,
            SegmentKind::Bars1m,
            2,
            2,
            std::slice::from_ref(&legacy_bar),
        )
        .unwrap();
        vault
            .catalog()
            .upsert_segment(&SegmentMeta {
                instrument: id.clone(),
                kind: SegmentKind::Bars1m,
                period: "2026-06".to_string(),
                rel_path: legacy_bar_rel.to_string(),
                price_scale: bar_hdr.price_scale,
                qty_scale: bar_hdr.qty_scale,
                record_count: bar_hdr.record_count,
                min_ts_ns: legacy_bar.open_ts_ns,
                max_ts_ns: legacy_bar.close_ts_ns,
                crc32: bar_hdr.crc32,
                byte_len: bar_len,
                updated_at_ns: 1,
            })
            .unwrap();

        // Seed legacy unencoded tick segment + catalog entry
        let legacy_tick = Tick {
            instrument: id.clone(),
            ts_ns: t1,
            last: Price::try_new(dec!(70000.00)).unwrap(),
            size: Qty::new(dec!(0.5)),
            bid: Some(Price::try_new(dec!(69999.50)).unwrap()),
            ask: Some(Price::try_new(dec!(70000.50)).unwrap()),
            session: SessionState::Regular,
        };
        let legacy_tick_rel = "segments/COINBASE/BTC_USD_LEGACY/ticks/2026-06.swv";
        let legacy_tick_abs = root.join(legacy_tick_rel);
        let (tick_hdr, tick_len) =
            write_ticks_segment(&legacy_tick_abs, 2, 1, std::slice::from_ref(&legacy_tick))
                .unwrap();
        vault
            .catalog()
            .upsert_segment(&SegmentMeta {
                instrument: id.clone(),
                kind: SegmentKind::Ticks,
                period: "2026-06".to_string(),
                rel_path: legacy_tick_rel.to_string(),
                price_scale: tick_hdr.price_scale,
                qty_scale: tick_hdr.qty_scale,
                record_count: tick_hdr.record_count,
                min_ts_ns: legacy_tick.ts_ns,
                max_ts_ns: legacy_tick.ts_ns,
                crc32: tick_hdr.crc32,
                byte_len: tick_len,
                updated_at_ns: 1,
            })
            .unwrap();

        // New writes must merge legacy history into the new percent-encoded paths and remove legacy files
        let new_bar = make_bar(&id, t2, step, dec!(70100.00));
        let bar_metas = vault
            .write_bars(&id, SegmentKind::Bars1m, std::slice::from_ref(&new_bar))
            .unwrap();
        assert_eq!(
            bar_metas[0].rel_path,
            "segments/COINBASE/BTC%2FUSD/bars_1m/2026-06.swv"
        );
        assert!(!legacy_bar_abs.exists());
        assert_eq!(
            vault.read_bars(&id, SegmentKind::Bars1m, t1, t2).unwrap(),
            vec![legacy_bar, new_bar]
        );

        let new_tick = Tick {
            instrument: id.clone(),
            ts_ns: t2,
            last: Price::try_new(dec!(70100.00)).unwrap(),
            size: Qty::new(dec!(0.25)),
            bid: None,
            ask: None,
            session: SessionState::Regular,
        };
        let tick_metas = vault
            .write_ticks(&id, std::slice::from_ref(&new_tick))
            .unwrap();
        assert_eq!(
            tick_metas[0].rel_path,
            "segments/COINBASE/BTC%2FUSD/ticks/2026-06.swv"
        );
        assert!(!legacy_tick_abs.exists());
        assert_eq!(
            vault.read_ticks(&id, t1, t2).unwrap(),
            vec![legacy_tick, new_tick]
        );
        assert!(vault.verify_all(Some(&id)).unwrap().iter().all(|r| r.ok));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn write_bars_keeps_shared_legacy_file_when_another_row_references_it() {
        let root = temp_vault_dir("legacy-shared");
        let vault = Vault::open(&root).unwrap();
        let slash_id = InstrumentId::try_new("COINBASE", "BTC/USD").unwrap();
        let under_id = InstrumentId::try_new("COINBASE", "BTC_USD").unwrap();
        let step = 60 * NANOS_PER_SEC;
        let t1 = ts_utc(2026, 6, 1, 10, 0);
        let t2 = ts_utc(2026, 6, 1, 10, 1);

        let shared_rel = "segments/COINBASE/BTC_USD/bars_1m/2026-06.swv";
        let shared_abs = root.join(shared_rel);
        let existing_bar = make_bar(&under_id, t1, step, dec!(71000.00));
        let (hdr, byte_len) =
            write_bars_segment(&shared_abs, SegmentKind::Bars1m, 2, 2, &[existing_bar]).unwrap();
        for inst in [&under_id, &slash_id] {
            vault
                .catalog()
                .upsert_segment(&SegmentMeta {
                    instrument: inst.clone(),
                    kind: SegmentKind::Bars1m,
                    period: "2026-06".to_string(),
                    rel_path: shared_rel.to_string(),
                    price_scale: hdr.price_scale,
                    qty_scale: hdr.qty_scale,
                    record_count: hdr.record_count,
                    min_ts_ns: t1,
                    max_ts_ns: t1 + step,
                    crc32: hdr.crc32,
                    byte_len,
                    updated_at_ns: 1,
                })
                .unwrap();
        }

        let new_slash_bar = make_bar(&slash_id, t2, step, dec!(70500.00));
        vault
            .write_bars(&slash_id, SegmentKind::Bars1m, &[new_slash_bar])
            .unwrap();
        assert!(shared_abs.exists());
        assert_eq!(
            vault
                .read_bars(&slash_id, SegmentKind::Bars1m, t1, t2)
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            vault
                .read_bars(&under_id, SegmentKind::Bars1m, t1, t2)
                .unwrap()
                .len(),
            1
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn find_and_recover_orphan_segments_after_simulated_crash() {
        let root = temp_vault_dir("orphans");
        let vault = Vault::open(&root).unwrap();
        let slash_id = InstrumentId::try_new("COINBASE", "BTC/USD").unwrap();
        let eth_id: InstrumentId = "BINANCE:ETHUSDT".parse().unwrap();
        let step = 60 * NANOS_PER_SEC;
        let t = ts_utc(2026, 10, 1, 12, 0);

        // Simulate crash after rename and before catalog commit
        let bar = make_bar(&slash_id, t, step, dec!(80000.25));
        let bar_rel = vault
            .relative_segment_path(&slash_id, SegmentKind::Bars1m, "2026-10")
            .unwrap();
        write_bars_segment(
            &root.join(&bar_rel),
            SegmentKind::Bars1m,
            2,
            2,
            std::slice::from_ref(&bar),
        )
        .unwrap();

        let tick = Tick {
            instrument: eth_id.clone(),
            ts_ns: t,
            last: Price::try_new(dec!(4100.50)).unwrap(),
            size: Qty::new(dec!(2.5)),
            bid: Some(Price::try_new(dec!(4100.00)).unwrap()),
            ask: Some(Price::try_new(dec!(4101.00)).unwrap()),
            session: SessionState::Regular,
        };
        let tick_rel = vault
            .relative_segment_path(&eth_id, SegmentKind::Ticks, "2026-10")
            .unwrap();
        write_ticks_segment(&root.join(&tick_rel), 2, 1, std::slice::from_ref(&tick)).unwrap();

        // Stray .tmp file must be ignored
        let tmp_file = root
            .join("segments")
            .join("BINANCE")
            .join("ETHUSDT")
            .join("ticks")
            .join(".2026-10.swv.99.0.tmp");
        fs::write(&tmp_file, b"partial").unwrap();

        assert!(vault.verify_all(None).unwrap().is_empty());
        let orphans = vault.find_orphan_segments().unwrap();
        assert_eq!(orphans, vec![tick_rel.clone(), bar_rel.clone()]);

        let recovered = vault.recover_orphans().unwrap();
        assert_eq!(recovered.len(), 2);
        assert!(vault.find_orphan_segments().unwrap().is_empty());
        assert_eq!(
            vault
                .read_bars(&slash_id, SegmentKind::Bars1m, t, t)
                .unwrap(),
            vec![bar]
        );
        assert_eq!(vault.read_ticks(&eth_id, t, t).unwrap(), vec![tick]);
        assert!(vault.verify_all(None).unwrap().iter().all(|r| r.ok));
        let _ = fs::remove_dir_all(&root);
    }
}
