//! Fixed-width little-endian `.swv` binary segment encoder, decoder, and verifier.

use crate::crc32::{Crc32, crc32};
use crate::{SWV_HEADER_LEN, SegmentKind, SwvHeader, VaultError};
use rust_decimal::Decimal;
use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use stockwise_types::{Bar, InstrumentId, MarketEvent, Price, Qty, SessionState, Tick, private_fs};

/// Maximum supported decimal scale (matches `rust_decimal::Decimal`).
pub const MAX_SCALE: u8 = 28;

/// Fixed payload record width in bytes for [`SegmentKind::Bars1m`] and [`SegmentKind::Bars1d`].
///
/// Layout (little-endian): `ts_ns: i64`, `close_ts_ns: i64`, `open_m: i64`,
/// `high_m: i64`, `low_m: i64`, `close_m: i64`, `vol_m: i64`.
pub const BAR_RECORD_LEN: usize = 56;

/// Fixed payload record width in bytes for [`SegmentKind::Ticks`].
///
/// Layout (little-endian): `ts_ns: i64`, `bid_m: i64`, `ask_m: i64`, `last_m: i64`,
/// `size_m: i64`, `session: u8` (`0` = Regular, `1` = PreMarket, `2` = PostMarket,
/// `3` = Closed), `pad: [u8; 7]`.
/// A value of `0` encodes absence for `bid_m` or `ask_m`.
pub const TICK_RECORD_LEN: usize = 48;

/// Fixed payload record width in bytes for [`SegmentKind::BookL2`].
///
/// Layout (little-endian): `ts_ns: i64`, `side: u8` (`0` = bid, `1` = ask), `pad: [u8; 7]`,
/// `price_m: i64`, `qty_m: i64`.
pub const BOOK_L2_RECORD_LEN: usize = 32;

const VERIFY_BUF_LEN: usize = 64 * 1024;
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Fixed-width Level-2 order-book delta record stored in [`SegmentKind::BookL2`] segments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BookL2Record {
    /// Event timestamp in UTC nanoseconds since Unix epoch.
    pub ts_ns: i64,
    /// Book side (`0` = bid, `1` = ask).
    pub side: u8,
    /// Scaled integer limit price mantissa.
    pub price_m: i64,
    /// Scaled integer quantity mantissa.
    pub qty_m: i64,
}

impl BookL2Record {
    /// Validate `side` (`0` = bid, `1` = ask) and encode into 32 little-endian bytes.
    pub fn encode(&self) -> Result<[u8; BOOK_L2_RECORD_LEN], VaultError> {
        if self.side > 1 {
            return Err(VaultError::InvalidRecord {
                reason: format!(
                    "invalid BookL2 side {}: expected 0 (bid) or 1 (ask)",
                    self.side
                ),
            });
        }
        let mut buf = [0_u8; BOOK_L2_RECORD_LEN];
        buf[0..8].copy_from_slice(&self.ts_ns.to_le_bytes());
        buf[8] = self.side;
        // bytes 9..16 remain zero-padded
        buf[16..24].copy_from_slice(&self.price_m.to_le_bytes());
        buf[24..32].copy_from_slice(&self.qty_m.to_le_bytes());
        Ok(buf)
    }

    /// Decode a 32-byte little-endian `BookL2` record. Reserved padding bytes `9..16` are ignored.
    pub fn decode(bytes: &[u8; BOOK_L2_RECORD_LEN]) -> Result<Self, VaultError> {
        let side = bytes[8];
        if side > 1 {
            return Err(VaultError::InvalidRecord {
                reason: format!("invalid BookL2 side {side}: expected 0 (bid) or 1 (ask)"),
            });
        }
        let ts_ns = read_i64_le(&bytes[0..8])?;
        let price_m = read_i64_le(&bytes[16..24])?;
        let qty_m = read_i64_le(&bytes[24..32])?;
        Ok(Self {
            ts_ns,
            side,
            price_m,
            qty_m,
        })
    }
}

/// Return the fixed record byte width for a [`SegmentKind`].
#[must_use]
pub const fn record_len(kind: SegmentKind) -> usize {
    match kind {
        SegmentKind::Ticks => TICK_RECORD_LEN,
        SegmentKind::BookL2 => BOOK_L2_RECORD_LEN,
        SegmentKind::Bars1m | SegmentKind::Bars1d => BAR_RECORD_LEN,
    }
}

/// Convert an exact `Decimal` into an `i64` mantissa at `scale` without floating-point math.
///
/// Trailing fractional zeros are stripped via [`Decimal::normalize`] before checking precision.
/// Returns [`VaultError::InvalidScale`] if `scale > 28`, [`VaultError::PrecisionLoss`] if the
/// normalized value requires more fractional digits than `scale`, or [`VaultError::Overflow`]
/// if the scaled mantissa does not fit in `i64`.
pub fn decimal_to_mantissa(
    value: Decimal,
    scale: u8,
    field: &'static str,
) -> Result<i64, VaultError> {
    if scale > MAX_SCALE {
        return Err(VaultError::InvalidScale { field, scale });
    }
    let normalized = value.normalize();
    let cur_scale = normalized.scale();
    let target_scale = u32::from(scale);
    if cur_scale > target_scale {
        return Err(VaultError::PrecisionLoss {
            field,
            value: value.to_string(),
            scale,
        });
    }
    let diff = target_scale - cur_scale;
    let factor = 10_i128
        .checked_pow(diff)
        .ok_or_else(|| VaultError::Overflow {
            field,
            value: value.to_string(),
            scale,
        })?;
    let scaled = normalized
        .mantissa()
        .checked_mul(factor)
        .ok_or_else(|| VaultError::Overflow {
            field,
            value: value.to_string(),
            scale,
        })?;
    i64::try_from(scaled).map_err(|_| VaultError::Overflow {
        field,
        value: value.to_string(),
        scale,
    })
}

/// Reconstruct an exact `Decimal` from an `i64` mantissa and decimal `scale`.
pub fn mantissa_to_decimal(
    mantissa: i64,
    scale: u8,
    field: &'static str,
) -> Result<Decimal, VaultError> {
    if scale > MAX_SCALE {
        return Err(VaultError::InvalidScale { field, scale });
    }
    Decimal::try_from_i128_with_scale(i128::from(mantissa), u32::from(scale)).map_err(|_| {
        VaultError::Overflow {
            field,
            value: mantissa.to_string(),
            scale,
        }
    })
}

/// Prices are saved with at least this many decimals.
const LEAST_DECIMALS: u8 = 4;

/// Round `prices` to as many decimals as fit in a file beside the most expensive of them, and to no
/// fewer than [`LEAST_DECIMALS`]. Prices that fit as they are stay as they are.
fn fit_prices<'a>(prices: impl Iterator<Item = &'a mut Price>) -> Result<(), VaultError> {
    let prices: Vec<&mut Price> = prices.collect();
    let decimals = |p: &&mut Price| p.as_decimal().normalize().scale();
    let (Some(most), Some(wanted)) = (
        prices.iter().map(|p| p.as_decimal()).max(),
        prices.iter().map(decimals).max(),
    ) else {
        return Ok(());
    };
    // The largest price that a file can hold with `scale` decimals.
    let fits = |scale: u32| most <= Decimal::from_i128_with_scale(i128::from(i64::MAX), scale);
    if fits(wanted) {
        return Ok(());
    }
    let least = u32::from(LEAST_DECIMALS);
    let scale = (least..wanted).rev().find(|s| fits(*s)).unwrap_or(least);
    for price in prices {
        *price = Price::try_new(price.as_decimal().round_dp(scale))?;
    }
    Ok(())
}

/// [`fit_prices`] for the bars of one file.
pub(crate) fn fit_bars(bars: &mut [Bar]) -> Result<(), VaultError> {
    fit_prices(
        bars.iter_mut()
            .flat_map(|b| [&mut b.open, &mut b.high, &mut b.low, &mut b.close]),
    )
}

/// [`fit_prices`] for the ticks of one file.
pub(crate) fn fit_ticks(ticks: &mut [Tick]) -> Result<(), VaultError> {
    fit_prices(ticks.iter_mut().flat_map(|t| {
        let quotes = t.bid.iter_mut().chain(&mut t.ask);
        std::iter::once(&mut t.last).chain(quotes)
    }))
}

/// Infer the minimal lossless `(price_scale, qty_scale)` pair for encoding a slice of bars.
pub fn infer_bars_scales(bars: &[Bar]) -> Result<(u8, u8), VaultError> {
    let mut price_scale = 0_u32;
    let mut qty_scale = 0_u32;
    for bar in bars {
        for px in [bar.open, bar.high, bar.low, bar.close] {
            price_scale = price_scale.max(px.as_decimal().normalize().scale());
        }
        qty_scale = qty_scale.max(bar.volume.normalize().scale());
    }
    let ps = u8::try_from(price_scale).map_err(|_| VaultError::InvalidScale {
        field: "price_scale",
        scale: u8::MAX,
    })?;
    let qs = u8::try_from(qty_scale).map_err(|_| VaultError::InvalidScale {
        field: "qty_scale",
        scale: u8::MAX,
    })?;
    if ps > MAX_SCALE {
        return Err(VaultError::InvalidScale {
            field: "price_scale",
            scale: ps,
        });
    }
    if qs > MAX_SCALE {
        return Err(VaultError::InvalidScale {
            field: "qty_scale",
            scale: qs,
        });
    }
    for bar in bars {
        let _ = decimal_to_mantissa(bar.open.as_decimal(), ps, "open")?;
        let _ = decimal_to_mantissa(bar.high.as_decimal(), ps, "high")?;
        let _ = decimal_to_mantissa(bar.low.as_decimal(), ps, "low")?;
        let _ = decimal_to_mantissa(bar.close.as_decimal(), ps, "close")?;
        let _ = decimal_to_mantissa(bar.volume, qs, "volume")?;
    }
    Ok((ps, qs))
}

/// Infer the minimal lossless `(price_scale, qty_scale)` pair for encoding a slice of ticks.
pub fn infer_ticks_scales(ticks: &[Tick]) -> Result<(u8, u8), VaultError> {
    let mut price_scale = 0_u32;
    let mut qty_scale = 0_u32;
    for tick in ticks {
        price_scale = price_scale.max(tick.last.as_decimal().normalize().scale());
        if let Some(bid) = tick.bid {
            price_scale = price_scale.max(bid.as_decimal().normalize().scale());
        }
        if let Some(ask) = tick.ask {
            price_scale = price_scale.max(ask.as_decimal().normalize().scale());
        }
        qty_scale = qty_scale.max(tick.size.as_decimal().normalize().scale());
    }
    let ps = u8::try_from(price_scale).map_err(|_| VaultError::InvalidScale {
        field: "price_scale",
        scale: u8::MAX,
    })?;
    let qs = u8::try_from(qty_scale).map_err(|_| VaultError::InvalidScale {
        field: "qty_scale",
        scale: u8::MAX,
    })?;
    if ps > MAX_SCALE {
        return Err(VaultError::InvalidScale {
            field: "price_scale",
            scale: ps,
        });
    }
    if qs > MAX_SCALE {
        return Err(VaultError::InvalidScale {
            field: "qty_scale",
            scale: qs,
        });
    }
    for tick in ticks {
        let _ = decimal_to_mantissa(tick.last.as_decimal(), ps, "last")?;
        if let Some(bid) = tick.bid {
            let _ = decimal_to_mantissa(bid.as_decimal(), ps, "bid")?;
        }
        if let Some(ask) = tick.ask {
            let _ = decimal_to_mantissa(ask.as_decimal(), ps, "ask")?;
        }
        let _ = decimal_to_mantissa(tick.size.as_decimal(), qs, "size")?;
    }
    Ok((ps, qs))
}

/// Atomically write an OHLCV bar segment (`Bars1m` or `Bars1d`) and return `(header, byte_len)`.
pub fn write_bars_segment(
    path: &Path,
    kind: SegmentKind,
    price_scale: u8,
    qty_scale: u8,
    bars: &[Bar],
) -> Result<(SwvHeader, u64), VaultError> {
    ensure_bar_kind(kind)?;
    validate_scales(price_scale, qty_scale)?;

    let mut payload =
        Vec::with_capacity(bars.len().checked_mul(BAR_RECORD_LEN).ok_or_else(|| {
            VaultError::InvalidRecord {
                reason: "bar segment byte size overflow".to_string(),
            }
        })?);
    for bar in bars {
        bar.validate()?;
        let open_m = decimal_to_mantissa(bar.open.as_decimal(), price_scale, "open")?;
        let high_m = decimal_to_mantissa(bar.high.as_decimal(), price_scale, "high")?;
        let low_m = decimal_to_mantissa(bar.low.as_decimal(), price_scale, "low")?;
        let close_m = decimal_to_mantissa(bar.close.as_decimal(), price_scale, "close")?;
        let vol_m = decimal_to_mantissa(bar.volume, qty_scale, "volume")?;
        payload.extend_from_slice(&bar.open_ts_ns.to_le_bytes());
        payload.extend_from_slice(&bar.close_ts_ns.to_le_bytes());
        payload.extend_from_slice(&open_m.to_le_bytes());
        payload.extend_from_slice(&high_m.to_le_bytes());
        payload.extend_from_slice(&low_m.to_le_bytes());
        payload.extend_from_slice(&close_m.to_le_bytes());
        payload.extend_from_slice(&vol_m.to_le_bytes());
    }

    let checksum = crc32(&payload);
    let header = SwvHeader::try_new(kind, price_scale, qty_scale, bars.len() as u64, checksum)?;
    let byte_len = write_atomic(path, &header, &payload)?;
    Ok((header, byte_len))
}

/// Read, verify (magic, kind, scales, exact length, CRC32), and decode an OHLCV bar segment.
pub fn read_bars_segment(path: &Path, instrument: &InstrumentId) -> Result<Vec<Bar>, VaultError> {
    let (header, payload) = read_and_verify_payload(path)?;
    ensure_bar_kind(header.kind)?;
    let count = usize::try_from(header.record_count).map_err(|_| VaultError::InvalidRecord {
        reason: format!(
            "record count {} exceeds platform usize",
            header.record_count
        ),
    })?;
    let mut bars = Vec::with_capacity(count);
    for chunk in payload.as_chunks::<BAR_RECORD_LEN>().0 {
        let open_ts_ns = read_i64_le(&chunk[0..8])?;
        let close_ts_ns = read_i64_le(&chunk[8..16])?;
        let open_m = read_i64_le(&chunk[16..24])?;
        let high_m = read_i64_le(&chunk[24..32])?;
        let low_m = read_i64_le(&chunk[32..40])?;
        let close_m = read_i64_le(&chunk[40..48])?;
        let vol_m = read_i64_le(&chunk[48..56])?;

        let bar = Bar {
            instrument: instrument.clone(),
            open_ts_ns,
            close_ts_ns,
            open: Price::from_mantissa(open_m, u32::from(header.price_scale))?,
            high: Price::from_mantissa(high_m, u32::from(header.price_scale))?,
            low: Price::from_mantissa(low_m, u32::from(header.price_scale))?,
            close: Price::from_mantissa(close_m, u32::from(header.price_scale))?,
            volume: mantissa_to_decimal(vol_m, header.qty_scale, "volume")?,
        };
        bar.validate()?;
        bars.push(bar);
    }
    Ok(bars)
}

/// Atomically write a [`SegmentKind::Ticks`] segment and return `(header, byte_len)`.
pub fn write_ticks_segment(
    path: &Path,
    price_scale: u8,
    qty_scale: u8,
    ticks: &[Tick],
) -> Result<(SwvHeader, u64), VaultError> {
    validate_scales(price_scale, qty_scale)?;

    let mut payload =
        Vec::with_capacity(ticks.len().checked_mul(TICK_RECORD_LEN).ok_or_else(|| {
            VaultError::InvalidRecord {
                reason: "tick segment byte size overflow".to_string(),
            }
        })?);
    for tick in ticks {
        tick.validate_l1()?;
        let bid_m = match tick.bid {
            Some(bid) => decimal_to_mantissa(bid.as_decimal(), price_scale, "bid")?,
            None => 0,
        };
        let ask_m = match tick.ask {
            Some(ask) => decimal_to_mantissa(ask.as_decimal(), price_scale, "ask")?,
            None => 0,
        };
        let last_m = decimal_to_mantissa(tick.last.as_decimal(), price_scale, "last")?;
        let size_m = decimal_to_mantissa(tick.size.as_decimal(), qty_scale, "size")?;
        payload.extend_from_slice(&tick.ts_ns.to_le_bytes());
        payload.extend_from_slice(&bid_m.to_le_bytes());
        payload.extend_from_slice(&ask_m.to_le_bytes());
        payload.extend_from_slice(&last_m.to_le_bytes());
        payload.extend_from_slice(&size_m.to_le_bytes());
        payload.push(encode_session_state(tick.session));
        payload.extend_from_slice(&[0_u8; 7]);
    }

    let checksum = crc32(&payload);
    let header = SwvHeader::try_new(
        SegmentKind::Ticks,
        price_scale,
        qty_scale,
        ticks.len() as u64,
        checksum,
    )?;
    let byte_len = write_atomic(path, &header, &payload)?;
    Ok((header, byte_len))
}

/// Read, verify, and decode a [`SegmentKind::Ticks`] segment into [`Tick`] records.
pub fn read_ticks_segment(path: &Path, instrument: &InstrumentId) -> Result<Vec<Tick>, VaultError> {
    let (header, payload) = read_and_verify_payload(path)?;
    if header.kind != SegmentKind::Ticks {
        return Err(VaultError::UnexpectedSegmentKind {
            expected: SegmentKind::Ticks,
            actual: header.kind,
        });
    }
    let count = usize::try_from(header.record_count).map_err(|_| VaultError::InvalidRecord {
        reason: format!(
            "record count {} exceeds platform usize",
            header.record_count
        ),
    })?;
    let mut ticks = Vec::with_capacity(count);
    for chunk in payload.as_chunks::<TICK_RECORD_LEN>().0 {
        let ts_ns = read_i64_le(&chunk[0..8])?;
        let bid_m = read_i64_le(&chunk[8..16])?;
        let ask_m = read_i64_le(&chunk[16..24])?;
        let last_m = read_i64_le(&chunk[24..32])?;
        let size_m = read_i64_le(&chunk[32..40])?;
        let session = decode_session_state(chunk[40])?;
        // bytes 41..48 are reserved zero padding

        let bid = if bid_m == 0 {
            None
        } else {
            Some(Price::from_mantissa(bid_m, u32::from(header.price_scale))?)
        };
        let ask = if ask_m == 0 {
            None
        } else {
            Some(Price::from_mantissa(ask_m, u32::from(header.price_scale))?)
        };
        let last = Price::from_mantissa(last_m, u32::from(header.price_scale))?;
        let size = Qty::new(mantissa_to_decimal(size_m, header.qty_scale, "size")?);

        let tick = Tick {
            instrument: instrument.clone(),
            ts_ns,
            last,
            size,
            bid,
            ask,
            session,
        };
        tick.validate_l1()?;
        ticks.push(tick);
    }
    Ok(ticks)
}

/// Read, verify, and decode a [`SegmentKind::Ticks`] segment as [`MarketEvent::Tick`] values.
pub fn read_ticks_as_events(
    path: &Path,
    instrument: &InstrumentId,
) -> Result<Vec<MarketEvent>, VaultError> {
    Ok(read_ticks_segment(path, instrument)?
        .into_iter()
        .map(MarketEvent::Tick)
        .collect())
}

/// Atomically write a [`SegmentKind::BookL2`] segment and return `(header, byte_len)`.
pub fn write_book_l2_segment(
    path: &Path,
    price_scale: u8,
    qty_scale: u8,
    records: &[BookL2Record],
) -> Result<(SwvHeader, u64), VaultError> {
    validate_scales(price_scale, qty_scale)?;

    let mut payload = Vec::with_capacity(
        records
            .len()
            .checked_mul(BOOK_L2_RECORD_LEN)
            .ok_or_else(|| VaultError::InvalidRecord {
                reason: "book L2 segment byte size overflow".to_string(),
            })?,
    );
    for rec in records {
        payload.extend_from_slice(&rec.encode()?);
    }
    let checksum = crc32(&payload);
    let header = SwvHeader::try_new(
        SegmentKind::BookL2,
        price_scale,
        qty_scale,
        records.len() as u64,
        checksum,
    )?;
    let byte_len = write_atomic(path, &header, &payload)?;
    Ok((header, byte_len))
}

/// Read, verify, and decode a [`SegmentKind::BookL2`] segment.
pub fn read_book_l2_segment(path: &Path) -> Result<(SwvHeader, Vec<BookL2Record>), VaultError> {
    let (header, payload) = read_and_verify_payload(path)?;
    if header.kind != SegmentKind::BookL2 {
        return Err(VaultError::UnexpectedSegmentKind {
            expected: SegmentKind::BookL2,
            actual: header.kind,
        });
    }
    let count = usize::try_from(header.record_count).map_err(|_| VaultError::InvalidRecord {
        reason: format!(
            "record count {} exceeds platform usize",
            header.record_count
        ),
    })?;
    let mut records = Vec::with_capacity(count);
    for chunk in payload.as_chunks::<BOOK_L2_RECORD_LEN>().0 {
        records.push(BookL2Record::decode(chunk)?);
    }
    Ok((header, records))
}

/// Stream-verify an `.swv` segment file's header, exact byte length, and payload CRC32
/// without allocating decoded records.
pub fn verify_segment_file(path: &Path) -> Result<(SwvHeader, u64), VaultError> {
    private_fs::tighten(path);
    let file = File::open(path).map_err(|err| io_err("open segment", path, err))?;
    let actual_len = file
        .metadata()
        .map_err(|err| io_err("stat segment", path, err))?
        .len();
    if actual_len < SWV_HEADER_LEN as u64 {
        return Err(VaultError::Truncated(
            usize::try_from(actual_len).unwrap_or(usize::MAX),
        ));
    }

    let mut reader = BufReader::new(file);
    let mut hdr_buf = [0_u8; SWV_HEADER_LEN];
    reader
        .read_exact(&mut hdr_buf)
        .map_err(|err| io_err("read header", path, err))?;
    let header = SwvHeader::decode(&hdr_buf)?;
    let expected_total = expected_total_len(&header, actual_len)?;
    check_file_length(expected_total, actual_len)?;

    let mut hasher = Crc32::new();
    let mut buf = [0_u8; VERIFY_BUF_LEN];
    let mut bytes_read = 0_u64;
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|err| io_err("stream payload", path, err))?;
        if n == 0 {
            break;
        }
        bytes_read = bytes_read.saturating_add(n as u64);
        hasher.update(&buf[..n]);
    }
    let final_total = (SWV_HEADER_LEN as u64).saturating_add(bytes_read);
    check_file_length(expected_total, final_total)?;

    let actual_crc = hasher.finalize();
    if actual_crc != header.crc32 {
        return Err(VaultError::CrcMismatch {
            expected: header.crc32,
            actual: actual_crc,
        });
    }
    Ok((header, final_total))
}

fn encode_session_state(session: SessionState) -> u8 {
    match session {
        SessionState::Regular => 0,
        SessionState::PreMarket => 1,
        SessionState::PostMarket => 2,
        SessionState::Closed => 3,
    }
}

fn decode_session_state(code: u8) -> Result<SessionState, VaultError> {
    match code {
        0 => Ok(SessionState::Regular),
        1 => Ok(SessionState::PreMarket),
        2 => Ok(SessionState::PostMarket),
        3 => Ok(SessionState::Closed),
        other => Err(VaultError::InvalidRecord {
            reason: format!(
                "invalid tick session state {other}: expected 0 (Regular), 1 (PreMarket), 2 (PostMarket), or 3 (Closed)"
            ),
        }),
    }
}

pub(crate) fn ensure_bar_kind(kind: SegmentKind) -> Result<(), VaultError> {
    match kind {
        SegmentKind::Bars1m | SegmentKind::Bars1d => Ok(()),
        other => Err(VaultError::UnexpectedSegmentKind {
            expected: SegmentKind::Bars1m,
            actual: other,
        }),
    }
}

fn validate_scales(price_scale: u8, qty_scale: u8) -> Result<(), VaultError> {
    if price_scale > MAX_SCALE {
        return Err(VaultError::InvalidScale {
            field: "price_scale",
            scale: price_scale,
        });
    }
    if qty_scale > MAX_SCALE {
        return Err(VaultError::InvalidScale {
            field: "qty_scale",
            scale: qty_scale,
        });
    }
    Ok(())
}

fn expected_total_len(header: &SwvHeader, actual_len: u64) -> Result<u64, VaultError> {
    let rec_len = record_len(header.kind) as u64;
    let payload_len =
        header
            .record_count
            .checked_mul(rec_len)
            .ok_or(VaultError::PayloadLengthMismatch {
                expected: u64::MAX,
                actual: actual_len,
            })?;
    payload_len
        .checked_add(SWV_HEADER_LEN as u64)
        .ok_or(VaultError::PayloadLengthMismatch {
            expected: u64::MAX,
            actual: actual_len,
        })
}

fn check_file_length(expected: u64, actual: u64) -> Result<(), VaultError> {
    if actual < expected {
        return Err(VaultError::Truncated(
            usize::try_from(actual).unwrap_or(usize::MAX),
        ));
    }
    if actual > expected {
        return Err(VaultError::PayloadLengthMismatch { expected, actual });
    }
    Ok(())
}

fn read_and_verify_payload(path: &Path) -> Result<(SwvHeader, Vec<u8>), VaultError> {
    private_fs::tighten(path);
    let bytes = fs::read(path).map_err(|err| io_err("read segment", path, err))?;
    let actual_len = bytes.len() as u64;
    if bytes.len() < SWV_HEADER_LEN {
        return Err(VaultError::Truncated(bytes.len()));
    }
    let header = SwvHeader::decode_slice(&bytes)?;
    let expected_total = expected_total_len(&header, actual_len)?;
    check_file_length(expected_total, actual_len)?;

    let payload = bytes[SWV_HEADER_LEN..].to_vec();
    let actual_crc = crc32(&payload);
    if actual_crc != header.crc32 {
        return Err(VaultError::CrcMismatch {
            expected: header.crc32,
            actual: actual_crc,
        });
    }
    Ok((header, payload))
}

fn read_i64_le(slice: &[u8]) -> Result<i64, VaultError> {
    let arr: [u8; 8] = slice.try_into().map_err(|_| VaultError::InvalidRecord {
        reason: format!("expected 8 bytes for i64, got {}", slice.len()),
    })?;
    Ok(i64::from_le_bytes(arr))
}

fn write_atomic(path: &Path, header: &SwvHeader, payload: &[u8]) -> Result<u64, VaultError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    private_fs::create_dir_all(parent).map_err(|err| io_err("create segment dir", parent, err))?;

    let tmp_path = unique_temp_path(path);
    let write_res = (|| -> Result<u64, VaultError> {
        // A crashed run with the same process id may have left this name behind.
        let _ = fs::remove_file(&tmp_path);
        let mut file = private_fs::create_new(&tmp_path)
            .map_err(|err| io_err("create temp segment", &tmp_path, err))?;
        let hdr_bytes = header.try_encode()?;
        file.write_all(&hdr_bytes)
            .map_err(|err| io_err("write header", &tmp_path, err))?;
        file.write_all(payload)
            .map_err(|err| io_err("write payload", &tmp_path, err))?;
        file.flush()
            .map_err(|err| io_err("flush temp segment", &tmp_path, err))?;
        file.sync_all()
            .map_err(|err| io_err("sync temp segment", &tmp_path, err))?;
        drop(file);
        fs::rename(&tmp_path, path).map_err(|err| io_err("rename temp segment", path, err))?;
        Ok((SWV_HEADER_LEN as u64).saturating_add(payload.len() as u64))
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

fn unique_temp_path(target: &Path) -> PathBuf {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "segment.swv".to_string());
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    parent.join(format!(".{name}.{pid}.{seq}.tmp"))
}

fn io_err(action: &str, path: &Path, err: std::io::Error) -> VaultError {
    VaultError::Io {
        context: format!("{action} {}", path.display()),
        message: err.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "stockwise-vault-seg-{label}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_bar(id: &InstrumentId, open_ts_ns: i64, close_ts_ns: i64, open: Decimal) -> Bar {
        Bar {
            instrument: id.clone(),
            open_ts_ns,
            close_ts_ns,
            open: Price::try_new(open).unwrap(),
            high: Price::try_new(open + dec!(10.25)).unwrap(),
            low: Price::try_new(open - dec!(5.50)).unwrap(),
            close: Price::try_new(open + dec!(2.75)).unwrap(),
            volume: dec!(1234.5678),
        }
    }

    #[test]
    fn decimal_mantissa_roundtrips_and_rejects_overflow_and_precision_loss() {
        let m = decimal_to_mantissa(dec!(123.4500), 2, "price").unwrap();
        assert_eq!(m, 12_345);
        assert_eq!(mantissa_to_decimal(m, 2, "price").unwrap(), dec!(123.45));

        let tiny = dec!(0.0000000000000000000000000001);
        assert_eq!(decimal_to_mantissa(tiny, 28, "tiny").unwrap(), 1);
        assert_eq!(mantissa_to_decimal(1, 28, "tiny").unwrap(), tiny);

        assert!(matches!(
            decimal_to_mantissa(dec!(1), 28, "overflow"),
            Err(VaultError::Overflow {
                field: "overflow",
                ..
            })
        ));
        assert!(matches!(
            decimal_to_mantissa(dec!(1.234), 2, "loss"),
            Err(VaultError::PrecisionLoss { field: "loss", .. })
        ));
        assert!(matches!(
            decimal_to_mantissa(dec!(1), 29, "bad_scale"),
            Err(VaultError::InvalidScale {
                field: "bad_scale",
                scale: 29
            })
        ));
    }

    #[test]
    fn bars_segment_roundtrips_verifies_and_detects_truncation_and_bit_flip() {
        let dir = temp_dir("bars");
        let path = dir.join("2026-01.swv");
        let id: InstrumentId = "BINANCE:BTCUSDT".parse().unwrap();
        let bars = vec![
            sample_bar(&id, 1_000, 61_000, dec!(64000.125)),
            sample_bar(&id, 61_000, 121_000, dec!(64005.50)),
        ];

        let (hdr, byte_len) = write_bars_segment(&path, SegmentKind::Bars1m, 4, 4, &bars).unwrap();
        assert_eq!(hdr.kind, SegmentKind::Bars1m);
        assert_eq!(hdr.record_count, 2);
        assert_eq!(byte_len, (SWV_HEADER_LEN + 2 * BAR_RECORD_LEN) as u64);

        let (v_hdr, v_len) = verify_segment_file(&path).unwrap();
        assert_eq!(v_hdr, hdr);
        assert_eq!(v_len, byte_len);

        let decoded = read_bars_segment(&path, &id).unwrap();
        assert_eq!(decoded, bars);

        // Truncated header
        let short_hdr_path = dir.join("short_hdr.swv");
        fs::write(&short_hdr_path, [0_u8; 16]).unwrap();
        assert_eq!(
            read_bars_segment(&short_hdr_path, &id),
            Err(VaultError::Truncated(16))
        );
        assert_eq!(
            verify_segment_file(&short_hdr_path),
            Err(VaultError::Truncated(16))
        );

        // Truncated payload
        let raw = fs::read(&path).unwrap();
        let trunc_path = dir.join("trunc.swv");
        fs::write(&trunc_path, &raw[..raw.len() - 5]).unwrap();
        assert_eq!(
            read_bars_segment(&trunc_path, &id),
            Err(VaultError::Truncated(raw.len() - 5))
        );
        assert_eq!(
            verify_segment_file(&trunc_path),
            Err(VaultError::Truncated(raw.len() - 5))
        );

        // Trailing extra bytes
        let mut extra = raw.clone();
        extra.push(0xFF);
        let extra_path = dir.join("extra.swv");
        fs::write(&extra_path, &extra).unwrap();
        assert_eq!(
            verify_segment_file(&extra_path),
            Err(VaultError::PayloadLengthMismatch {
                expected: byte_len,
                actual: byte_len + 1,
            })
        );

        // Single-bit flip in payload
        let mut flipped = raw;
        flipped[SWV_HEADER_LEN + 10] ^= 0x04;
        let flip_path = dir.join("flip.swv");
        fs::write(&flip_path, &flipped).unwrap();
        assert!(matches!(
            read_bars_segment(&flip_path, &id),
            Err(VaultError::CrcMismatch { .. })
        ));
        assert!(matches!(
            verify_segment_file(&flip_path),
            Err(VaultError::CrcMismatch { .. })
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ticks_and_book_l2_segments_roundtrip_and_preserve_absent_quotes() {
        let dir = temp_dir("ticks");
        let id: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let ticks = vec![
            Tick {
                instrument: id.clone(),
                ts_ns: 1_000,
                last: Price::try_new(dec!(190.50)).unwrap(),
                size: Qty::new(dec!(100)),
                bid: Some(Price::try_new(dec!(190.45)).unwrap()),
                ask: Some(Price::try_new(dec!(190.55)).unwrap()),
                session: SessionState::Regular,
            },
            Tick {
                instrument: id.clone(),
                ts_ns: 2_000,
                last: Price::try_new(dec!(190.60)).unwrap(),
                size: Qty::new(dec!(0)),
                bid: None,
                ask: Some(Price::try_new(dec!(190.65)).unwrap()),
                session: SessionState::Regular,
            },
        ];

        let tick_path = dir.join("ticks.swv");
        let (hdr, byte_len) = write_ticks_segment(&tick_path, 2, 0, &ticks).unwrap();
        assert_eq!(byte_len, (SWV_HEADER_LEN + 2 * TICK_RECORD_LEN) as u64);
        assert_eq!(verify_segment_file(&tick_path).unwrap(), (hdr, byte_len));
        assert_eq!(read_ticks_segment(&tick_path, &id).unwrap(), ticks);
        let events = read_ticks_as_events(&tick_path, &id).unwrap();
        assert_eq!(events.len(), 2);
        assert!(matches!(events[0], MarketEvent::Tick(_)));

        // Kind mismatch check
        assert_eq!(
            read_bars_segment(&tick_path, &id),
            Err(VaultError::UnexpectedSegmentKind {
                expected: SegmentKind::Bars1m,
                actual: SegmentKind::Ticks,
            })
        );

        // BookL2 roundtrip
        let book_path = dir.join("book.swv");
        let records = vec![
            BookL2Record {
                ts_ns: 100,
                side: 0,
                price_m: 19_045,
                qty_m: 500,
            },
            BookL2Record {
                ts_ns: 101,
                side: 1,
                price_m: 19_055,
                qty_m: 300,
            },
        ];
        let (b_hdr, b_len) = write_book_l2_segment(&book_path, 2, 0, &records).unwrap();
        assert_eq!(b_len, (SWV_HEADER_LEN + 2 * BOOK_L2_RECORD_LEN) as u64);
        let (decoded_hdr, decoded_recs) = read_book_l2_segment(&book_path).unwrap();
        assert_eq!(decoded_hdr, b_hdr);
        assert_eq!(decoded_recs, records);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ticks_preserve_all_session_states_and_reject_invalid_code() {
        let dir = temp_dir("sessions");
        let id: InstrumentId = "NSE:RELIANCE".parse().unwrap();
        let sessions = [
            SessionState::Regular,
            SessionState::PreMarket,
            SessionState::PostMarket,
            SessionState::Closed,
        ];
        assert_eq!(encode_session_state(SessionState::Regular), 0);
        assert_eq!(encode_session_state(SessionState::PreMarket), 1);
        assert_eq!(encode_session_state(SessionState::PostMarket), 2);
        assert_eq!(encode_session_state(SessionState::Closed), 3);

        let ticks: Vec<Tick> = sessions
            .iter()
            .enumerate()
            .map(|(idx, &session)| Tick {
                instrument: id.clone(),
                ts_ns: 10_000 + idx as i64,
                last: Price::try_new(dec!(2500.25)).unwrap(),
                size: Qty::new(dec!(10)),
                bid: Some(Price::try_new(dec!(2500.00)).unwrap()),
                ask: Some(Price::try_new(dec!(2500.50)).unwrap()),
                session,
            })
            .collect();

        let path = dir.join("sessions.swv");
        let (_hdr, byte_len) = write_ticks_segment(&path, 2, 0, &ticks).unwrap();
        assert_eq!(byte_len, (SWV_HEADER_LEN + 4 * TICK_RECORD_LEN) as u64);
        let decoded = read_ticks_segment(&path, &id).unwrap();
        assert_eq!(decoded, ticks);

        // Corrupt session byte with invalid code and recompute header CRC32
        let mut raw = fs::read(&path).unwrap();
        raw[SWV_HEADER_LEN + 40] = 9;
        let new_crc = crc32(&raw[SWV_HEADER_LEN..]);
        raw[16..20].copy_from_slice(&new_crc.to_le_bytes());
        let bad_path = dir.join("bad_session.swv");
        fs::write(&bad_path, &raw).unwrap();
        assert!(matches!(
            read_ticks_segment(&bad_path, &id),
            Err(VaultError::InvalidRecord { .. })
        ));

        let _ = fs::remove_dir_all(&dir);
    }
}
