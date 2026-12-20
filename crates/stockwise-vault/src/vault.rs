//! High-level partitioned `.swv` market-data vault API.

use crate::catalog::{Catalog, SegmentMeta};
use crate::segment::{
    ensure_bar_kind, infer_bars_scales, infer_ticks_scales, read_bars_segment, read_ticks_segment,
    verify_segment_file, write_bars_segment, write_ticks_segment,
};
use crate::{SegmentKind, VaultError};
use chrono::{DateTime, Datelike};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use stockwise_types::{Bar, InstrumentId, Tick, TypesError};

const NANOS_PER_SEC: i64 = 1_000_000_000;

/// Per-segment integrity check report returned by [`Vault::verify_all`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyResult {
    /// Catalog metadata row checked against disk.
    pub segment: SegmentMeta,
    /// `true` when the segment file exists, matches catalog metadata, and passes CRC32.
    pub ok: bool,
    /// Error description when `ok == false`.
    pub error: Option<String>,
}

/// Local market-data vault combining partitioned `.swv` files and a SQLite WAL catalog.
#[derive(Debug)]
pub struct Vault {
    root: PathBuf,
    segments_dir: PathBuf,
    catalog: Catalog,
}

impl Vault {
    /// Open (or initialize) a vault at `root`, creating `segments/` and `catalog.db`.
    pub fn open(root: &Path) -> Result<Self, VaultError> {
        let segments_dir = root.join("segments");
        fs::create_dir_all(&segments_dir).map_err(|err| VaultError::Io {
            context: format!("create vault segments dir {}", segments_dir.display()),
            message: err.to_string(),
        })?;
        let catalog = Catalog::open(&root.join("catalog.db"))?;
        Ok(Self {
            root: root.to_path_buf(),
            segments_dir,
            catalog,
        })
    }

    /// Resolve the default local vault directory (`dirs::data_local_dir()/stockwise/vault`,
    /// falling back to `~/.stockwise/vault`).
    #[must_use]
    pub fn default_dir() -> PathBuf {
        dirs::data_local_dir()
            .map(|dir| dir.join("stockwise").join("vault"))
            .or_else(|| dirs::home_dir().map(|home| home.join(".stockwise").join("vault")))
            .unwrap_or_else(|| PathBuf::from(".stockwise").join("vault"))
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

    /// Partition `bars` by UTC `YYYY-MM`, merge with existing segments on disk, write `.swv`
    /// files atomically, and register updated metadata in `catalog.db`.
    pub fn write_bars(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
        bars: &[Bar],
    ) -> Result<Vec<SegmentMeta>, VaultError> {
        ensure_bar_kind(kind)?;
        if bars.is_empty() {
            return Ok(Vec::new());
        }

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

        let mut written = Vec::with_capacity(partitions.len());
        let updated_at_ns = now_unix_ns();
        for (period, incoming) in partitions {
            let rel_path = self.relative_segment_path(instrument, kind, &period)?;
            let abs_path = self.resolve_segment_path(&rel_path)?;

            // Merge idempotently with any existing monthly segment keyed by open_ts_ns.
            let mut merged_map: BTreeMap<i64, Bar> = BTreeMap::new();
            if abs_path.exists() {
                for existing in read_bars_segment(&abs_path, instrument)? {
                    merged_map.insert(existing.open_ts_ns, existing);
                }
            }
            for bar in incoming {
                merged_map.insert(bar.open_ts_ns, bar);
            }
            let merged: Vec<Bar> = merged_map.into_values().collect();
            let (price_scale, qty_scale) = infer_bars_scales(&merged)?;
            let (header, byte_len) =
                write_bars_segment(&abs_path, kind, price_scale, qty_scale, &merged)?;

            let min_ts_ns = merged.first().map(|b| b.open_ts_ns).unwrap_or(0);
            let max_ts_ns = merged
                .iter()
                .map(|b| b.close_ts_ns)
                .max()
                .unwrap_or(min_ts_ns);

            let meta = SegmentMeta {
                instrument: instrument.clone(),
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
            written.push(meta);
        }
        Ok(written)
    }

    /// Read sorted, deduplicated bars for `instrument` and `kind` with
    /// `open_ts_ns` in `[from_ts_ns, to_ts_ns]`.
    pub fn read_bars(
        &self,
        instrument: &InstrumentId,
        kind: SegmentKind,
        from_ts_ns: i64,
        to_ts_ns: i64,
    ) -> Result<Vec<Bar>, VaultError> {
        ensure_bar_kind(kind)?;
        if from_ts_ns > to_ts_ns {
            return Ok(Vec::new());
        }
        let segments = self
            .catalog
            .find_segments(instrument, kind, from_ts_ns, to_ts_ns)?;
        let mut by_open_ts: BTreeMap<i64, Bar> = BTreeMap::new();
        for meta in segments {
            let path = self.resolve_segment_path(&meta.rel_path)?;
            for bar in read_bars_segment(&path, instrument)? {
                if bar.open_ts_ns >= from_ts_ns && bar.open_ts_ns <= to_ts_ns {
                    by_open_ts.insert(bar.open_ts_ns, bar);
                }
            }
        }
        Ok(by_open_ts.into_values().collect())
    }

    /// Partition `ticks` by UTC `YYYY-MM`, merge with existing segments on disk, write `.swv`
    /// files atomically, and register updated metadata in `catalog.db`.
    pub fn write_ticks(
        &self,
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

        let mut written = Vec::with_capacity(partitions.len());
        let updated_at_ns = now_unix_ns();
        for (period, incoming) in partitions {
            let rel_path = self.relative_segment_path(instrument, SegmentKind::Ticks, &period)?;
            let abs_path = self.resolve_segment_path(&rel_path)?;

            let mut merged = Vec::new();
            if abs_path.exists() {
                merged.extend(read_ticks_segment(&abs_path, instrument)?);
            }
            merged.extend(incoming);
            merged.sort_by_key(|t| {
                (
                    t.ts_ns,
                    t.last.as_decimal(),
                    t.size.as_decimal(),
                    t.bid.map(|p| p.as_decimal()),
                    t.ask.map(|p| p.as_decimal()),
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
            self.catalog.upsert_segment(&meta)?;
            written.push(meta);
        }
        Ok(written)
    }

    /// Read sorted ticks for `instrument` with `ts_ns` in `[from_ts_ns, to_ts_ns]`.
    pub fn read_ticks(
        &self,
        instrument: &InstrumentId,
        from_ts_ns: i64,
        to_ts_ns: i64,
    ) -> Result<Vec<Tick>, VaultError> {
        if from_ts_ns > to_ts_ns {
            return Ok(Vec::new());
        }
        let segments =
            self.catalog
                .find_segments(instrument, SegmentKind::Ticks, from_ts_ns, to_ts_ns)?;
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
            )
        });
        Ok(ticks)
    }

    /// List cataloged segments, optionally filtered by `InstrumentId`.
    pub fn list_segments(
        &self,
        filter: Option<&InstrumentId>,
    ) -> Result<Vec<SegmentMeta>, VaultError> {
        self.catalog.list_segments(filter)
    }

    /// Verify integrity (path safety, existence, exact length, header metadata match, and CRC32)
    /// for all cataloged segments matching `filter`.
    #[must_use]
    pub fn verify_all(&self, filter: Option<&InstrumentId>) -> Vec<VerifyResult> {
        let Ok(segments) = self.catalog.list_segments(filter) else {
            return Vec::new();
        };
        segments
            .into_iter()
            .map(|segment| {
                let res = self.verify_one(&segment);
                match res {
                    Ok(()) => VerifyResult {
                        segment,
                        ok: true,
                        error: None,
                    },
                    Err(err) => VerifyResult {
                        segment,
                        ok: false,
                        error: Some(err.to_string()),
                    },
                }
            })
            .collect()
    }

    fn verify_one(&self, meta: &SegmentMeta) -> Result<(), VaultError> {
        let path = self.resolve_segment_path(&meta.rel_path)?;
        let (header, byte_len) = verify_segment_file(&path)?;
        if header.kind != meta.kind {
            return Err(VaultError::UnexpectedSegmentKind {
                expected: meta.kind,
                actual: header.kind,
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

    fn relative_segment_path(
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

    fn resolve_segment_path(&self, rel_path: &str) -> Result<PathBuf, VaultError> {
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
        let mut resolved = self.root.join("segments");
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
        if count != 4 || !resolved.starts_with(&self.segments_dir) {
            return Err(VaultError::InvalidPath {
                path: rel_path.to_string(),
            });
        }
        Ok(resolved)
    }
}

/// Sanitize an arbitrary venue/symbol/period string into a single traversal-safe path component.
///
/// Replaces any character outside `[A-Za-z0-9._-]` with `_`, collapses `..` sequences, and
/// replaces leading/trailing `.` characters so the result can never traverse parent directories.
pub fn sanitize_path_component(raw: &str) -> Result<String, VaultError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(VaultError::InvalidPath {
            path: raw.to_string(),
        });
    }
    let mut sanitized: String = trimmed
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    while sanitized.contains("..") {
        sanitized = sanitized.replace("..", "_");
    }
    let mut bytes = sanitized.into_bytes();
    for b in &mut bytes {
        if *b == b'.' {
            *b = b'_';
        } else {
            break;
        }
    }
    for b in bytes.iter_mut().rev() {
        if *b == b'.' {
            *b = b'_';
        } else {
            break;
        }
    }
    let cleaned = String::from_utf8(bytes).map_err(|_| VaultError::InvalidPath {
        path: raw.to_string(),
    })?;
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return Err(VaultError::InvalidPath {
            path: raw.to_string(),
        });
    }
    Ok(cleaned)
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

fn now_unix_ns() -> i64 {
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
        let report = vault.verify_all(Some(&btc));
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
        let bad_report = vault.verify_all(Some(&btc));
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
        assert!(vault.verify_all(Some(&eth)).iter().all(|r| r.ok));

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
}
