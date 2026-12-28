//! Local chunked binary `.swv` market-data vault and SQLite WAL catalog for StockWise.

mod bars_csv;
pub mod catalog;
mod copy;
pub mod crc32;
mod damage;
mod names;
mod own;
pub mod segment;
mod units;
pub mod vault;

pub use bars_csv::{BadRow, CsvBars, ReadBars, read_bars_csv};
pub use catalog::{Catalog, SegmentMeta};
pub use copy::{CopiedPrices, copy_segments};
pub use crc32::{Crc32, crc32};
pub use damage::{Damaged, SetAside};
pub use own::OwnPrices;
pub use segment::{
    BAR_RECORD_LEN, BOOK_L2_RECORD_LEN, BookL2Record, MAX_SCALE, TICK_RECORD_LEN,
    decimal_to_mantissa, infer_bars_scales, infer_ticks_scales, mantissa_to_decimal,
    read_bars_segment, read_book_l2_segment, read_ticks_as_events, read_ticks_segment, record_len,
    verify_segment_file, write_bars_segment, write_book_l2_segment, write_ticks_segment,
};
pub use vault::{
    Vault, VerifyResult, detect_bar_gaps, merge_bar_streams, sanitize_path_component, series_key,
};

use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;
use stockwise_types::TypesError;
use thiserror::Error;

/// Crate identifier used during workspace initialization checks.
pub const CRATE_NAME: &str = env!("CARGO_PKG_NAME");

/// Four-byte magic prefix identifying a version-1 StockWise Vault segment (`.swv`).
pub const SWV_MAGIC: [u8; 4] = *b"SWV1";

/// Fixed encoded header length in bytes.
pub const SWV_HEADER_LEN: usize = 32;

/// Payload record layout stored inside an `.swv` segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum SegmentKind {
    /// Fixed-width delta-timestamped trade tick records.
    Ticks = 1,
    /// Fixed-width L2 order-book delta records.
    BookL2 = 2,
    /// Fixed-width 1-minute OHLCV bar records.
    Bars1m = 3,
    /// Fixed-width daily OHLCV bar records.
    Bars1d = 4,
}

impl SegmentKind {
    /// Canonical lowercase identifier used in vault paths and SQLite catalog rows.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ticks => "ticks",
            Self::BookL2 => "book_l2",
            Self::Bars1m => "bars_1m",
            Self::Bars1d => "bars_1d",
        }
    }
}

impl fmt::Display for SegmentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SegmentKind {
    type Err = VaultError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "ticks" => Ok(Self::Ticks),
            "book_l2" => Ok(Self::BookL2),
            "bars_1m" => Ok(Self::Bars1m),
            "bars_1d" => Ok(Self::Bars1d),
            other => Err(VaultError::InvalidRecord {
                reason: format!("unknown segment kind name: {other:?}"),
            }),
        }
    }
}

/// Typed error boundary for `.swv` vault segment parsing, storage, and catalog operations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum VaultError {
    /// Segment header magic did not match [`SWV_MAGIC`].
    #[error("invalid SWV magic bytes: expected {SWV_MAGIC:?}, got {0:?}")]
    InvalidMagic([u8; 4]),

    /// The segment was written by a newer version, so nothing says that it is damaged.
    #[error(
        "this price file has format SWV{0}, but this version reads up to SWV1; update stockwise"
    )]
    NewerSegment(char),

    /// The catalog was written by a newer version, which may store what this one would miss.
    #[error(
        "the index of the saved prices has format {found}, but this version reads up to {supported}; update stockwise"
    )]
    NewerCatalog {
        /// Format found in the file.
        found: i64,
        /// Newest format this version knows.
        supported: i64,
    },

    /// Segment kind discriminant was not a recognized [`SegmentKind`].
    #[error("unknown SWV segment kind: {0}")]
    UnknownSegmentKind(u8),

    /// Decimal scale exceeded `rust_decimal::Decimal` maximum (`28`).
    #[error("invalid {field} scale {scale}: must be <= 28")]
    InvalidScale {
        /// Header field name (`"price_scale"` or `"qty_scale"`).
        field: &'static str,
        /// Rejected scale value.
        scale: u8,
    },

    /// Header or segment payload was shorter than expected.
    #[error("truncated SWV data: got {0} bytes")]
    Truncated(usize),

    /// Segment file length exceeded the byte length declared in its header.
    #[error("SWV payload length mismatch: expected {expected} bytes, got {actual} bytes")]
    PayloadLengthMismatch {
        /// Expected total file length in bytes (header + records).
        expected: u64,
        /// Actual total file length in bytes.
        actual: u64,
    },

    /// Segment payload kind did not match the caller's expected [`SegmentKind`].
    #[error("unexpected SWV segment kind: expected {expected}, got {actual}")]
    UnexpectedSegmentKind {
        /// Kind required by the operation.
        expected: SegmentKind,
        /// Kind found in the header or argument.
        actual: SegmentKind,
    },

    /// Computed payload CRC32 differed from the checksum stored in [`SwvHeader`].
    #[error("SWV CRC32 mismatch: expected 0x{expected:08X}, got 0x{actual:08X}")]
    CrcMismatch {
        /// CRC32 stored in the segment header.
        expected: u32,
        /// CRC32 computed from the payload bytes.
        actual: u32,
    },

    /// Segment header decimal scale differed from the scale recorded in the catalog.
    #[error("SWV {field} scale mismatch: expected {expected}, got {actual}")]
    ScaleMismatch {
        /// Header field name (`"price_scale"` or `"qty_scale"`).
        field: &'static str,
        /// Scale recorded in the catalog metadata.
        expected: u8,
        /// Scale found in the segment header.
        actual: u8,
    },

    /// Scaling a `Decimal` value to an `i64` mantissa overflowed.
    #[error("integer overflow converting {field} value {value} at scale {scale}")]
    Overflow {
        /// Field name being encoded.
        field: &'static str,
        /// Decimal value formatted as string.
        value: String,
        /// Target decimal scale.
        scale: u8,
    },

    /// Scaling a `Decimal` value to a coarser scale would silently lose precision.
    #[error("precision loss converting {field} value {value} to scale {scale}")]
    PrecisionLoss {
        /// Field name being encoded.
        field: &'static str,
        /// Decimal value formatted as string.
        value: String,
        /// Target decimal scale.
        scale: u8,
    },

    /// A segment record failed domain or layout validation.
    #[error("invalid vault record: {reason}")]
    InvalidRecord {
        /// Description of the violated invariant.
        reason: String,
    },

    /// A path component or segment path failed traversal/safety checks.
    #[error("invalid vault path: {path}")]
    InvalidPath {
        /// Rejected path or component string.
        path: String,
    },

    /// A UTC nanosecond timestamp could not be converted to a calendar period.
    #[error("invalid UTC timestamp in nanoseconds: {0}")]
    InvalidTimestamp(i64),

    /// Filesystem I/O failure.
    #[error("vault I/O error ({context}): {message}")]
    Io {
        /// Operation context (path/action).
        context: String,
        /// Error message from `std::io::Error`.
        message: String,
    },

    /// SQLite catalog failure.
    #[error("vault catalog SQLite error ({context}): {message}")]
    Sqlite {
        /// Operation context.
        context: String,
        /// Error message from `rusqlite::Error`.
        message: String,
    },

    /// Saved prices whose currency the price feed has not named yet, so they mean nothing.
    #[error(
        "the currency of the saved prices of {instrument} is not known yet, and its symbol does not tell; \
         it is saved the next time its history is downloaded"
    )]
    UnknownCurrency {
        /// The listing.
        instrument: String,
    },

    /// The price feed names another currency than the saved prices are in.
    #[error(
        "{instrument} was saved in {saved}, and the price feed now quotes it in {now}; \
         the new prices were not added to the saved ones. If the change is right, \
         `stockwise order currency` with the symbol and the new code sets the saved ones aside and starts again"
    )]
    CurrencyChanged {
        /// The listing.
        instrument: String,
        /// Unit of the saved prices.
        saved: String,
        /// Unit the feed names now.
        now: String,
    },

    /// JSON serialization/deserialization failure.
    #[error("vault JSON error ({context}): {message}")]
    Json {
        /// Operation context.
        context: String,
        /// Error message from `serde_json::Error`.
        message: String,
    },

    /// Domain validation error propagated from `stockwise-types`.
    #[error(transparent)]
    Types(#[from] TypesError),
}

/// Fixed 32-byte little-endian header at the start of every `.swv` segment file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwvHeader {
    /// Magic signature ([`SWV_MAGIC`]).
    pub magic: [u8; 4],
    /// Record payload layout stored in this segment.
    pub kind: SegmentKind,
    /// Fixed decimal scale for integer price mantissas (`0..=28`).
    pub price_scale: u8,
    /// Fixed decimal scale for integer quantity mantissas (`0..=28`).
    pub qty_scale: u8,
    /// Number of fixed-width records following this header.
    pub record_count: u64,
    /// CRC32 checksum covering the segment payload bytes.
    pub crc32: u32,
}

impl TryFrom<u8> for SegmentKind {
    type Error = VaultError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Ticks),
            2 => Ok(Self::BookL2),
            3 => Ok(Self::Bars1m),
            4 => Ok(Self::Bars1d),
            other => Err(VaultError::UnknownSegmentKind(other)),
        }
    }
}

impl VaultError {
    /// Whether a newer StockWise wrote the file, so that it is not damaged and must be kept.
    #[must_use]
    pub const fn is_newer(&self) -> bool {
        matches!(self, Self::NewerSegment(_) | Self::NewerCatalog { .. })
    }
}

fn check_magic(magic: [u8; 4]) -> Result<(), VaultError> {
    match magic {
        SWV_MAGIC => Ok(()),
        [b'S', b'W', b'V', newer @ b'2'..=b'9'] => Err(VaultError::NewerSegment(newer.into())),
        other => Err(VaultError::InvalidMagic(other)),
    }
}

impl SwvHeader {
    /// Construct a new header stamped with [`SWV_MAGIC`].
    #[must_use]
    pub const fn new(
        kind: SegmentKind,
        price_scale: u8,
        qty_scale: u8,
        record_count: u64,
        crc32: u32,
    ) -> Self {
        Self {
            magic: SWV_MAGIC,
            kind,
            price_scale,
            qty_scale,
            record_count,
            crc32,
        }
    }

    /// Validate header invariants (`magic == SWV_MAGIC`, scales `<= 28`).
    pub fn validate(&self) -> Result<(), VaultError> {
        check_magic(self.magic)?;
        if self.price_scale > 28 {
            return Err(VaultError::InvalidScale {
                field: "price_scale",
                scale: self.price_scale,
            });
        }
        if self.qty_scale > 28 {
            return Err(VaultError::InvalidScale {
                field: "qty_scale",
                scale: self.qty_scale,
            });
        }
        Ok(())
    }

    /// Construct and validate a new header stamped with [`SWV_MAGIC`].
    pub fn try_new(
        kind: SegmentKind,
        price_scale: u8,
        qty_scale: u8,
        record_count: u64,
        crc32: u32,
    ) -> Result<Self, VaultError> {
        let header = Self::new(kind, price_scale, qty_scale, record_count, crc32);
        header.validate()?;
        Ok(header)
    }

    /// Validate and encode this header into a 32-byte little-endian buffer.
    pub fn try_encode(&self) -> Result<[u8; SWV_HEADER_LEN], VaultError> {
        self.validate()?;
        Ok(self.encode())
    }

    /// Decode and validate a header from an arbitrary byte slice.
    pub fn decode_slice(bytes: &[u8]) -> Result<Self, VaultError> {
        let arr: &[u8; SWV_HEADER_LEN] = bytes
            .get(..SWV_HEADER_LEN)
            .and_then(|s| s.try_into().ok())
            .ok_or(VaultError::Truncated(bytes.len()))?;
        Self::decode(arr)
    }

    /// Encode this header into a 32-byte little-endian buffer.
    ///
    /// Layout:
    /// - `0..4`: `magic` (`*b"SWV1"`)
    /// - `4`: `kind` (`u8`)
    /// - `5`: `price_scale` (`u8`)
    /// - `6`: `qty_scale` (`u8`)
    /// - `7`: reserved (`0`)
    /// - `8..16`: `record_count` (`u64` LE)
    /// - `16..20`: `crc32` (`u32` LE)
    /// - `20..32`: reserved (`0`)
    #[must_use]
    pub fn encode(&self) -> [u8; SWV_HEADER_LEN] {
        let mut buf = [0_u8; SWV_HEADER_LEN];
        buf[0..4].copy_from_slice(&self.magic);
        buf[4] = self.kind as u8;
        buf[5] = self.price_scale;
        buf[6] = self.qty_scale;
        buf[8..16].copy_from_slice(&self.record_count.to_le_bytes());
        buf[16..20].copy_from_slice(&self.crc32.to_le_bytes());
        buf
    }

    /// Decode and validate a 32-byte little-endian header buffer.
    /// Reserved bytes (`7`, `20..32`) are ignored for forward compatibility.
    pub fn decode(bytes: &[u8; SWV_HEADER_LEN]) -> Result<Self, VaultError> {
        let magic = [bytes[0], bytes[1], bytes[2], bytes[3]];
        check_magic(magic)?;
        let kind = SegmentKind::try_from(bytes[4])?;
        let price_scale = bytes[5];
        if price_scale > 28 {
            return Err(VaultError::InvalidScale {
                field: "price_scale",
                scale: price_scale,
            });
        }
        let qty_scale = bytes[6];
        if qty_scale > 28 {
            return Err(VaultError::InvalidScale {
                field: "qty_scale",
                scale: qty_scale,
            });
        }
        let record_count = u64::from_le_bytes([
            bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
        ]);
        let crc32 = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        Ok(Self {
            magic,
            kind,
            price_scale,
            qty_scale,
            record_count,
            crc32,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vault_links_core() {
        assert_eq!(CRATE_NAME, "stockwise-vault");
        assert_eq!(stockwise_types::CRATE_NAME, "stockwise-types");
        assert_eq!(stockwise_bus::CRATE_NAME, "stockwise-bus");
    }

    #[test]
    fn swv_header_roundtrips_all_segment_kinds() {
        for kind in [
            SegmentKind::Ticks,
            SegmentKind::BookL2,
            SegmentKind::Bars1m,
            SegmentKind::Bars1d,
        ] {
            let header = SwvHeader::new(kind, 8, 6, 1_234_567_890, 0xDEAD_BEEF);
            let encoded = header.encode();
            assert_eq!(&encoded[..4], b"SWV1");
            assert_eq!(encoded.len(), 32);
            let decoded = SwvHeader::decode(&encoded).unwrap();
            assert_eq!(decoded, header);
        }
    }

    #[test]
    fn swv_header_rejects_bad_magic_and_kind_and_scale() {
        let mut bytes = SwvHeader::new(SegmentKind::Ticks, 2, 0, 42, 7).encode();
        bytes[0..4].copy_from_slice(b"BAD!");
        assert_eq!(
            SwvHeader::decode(&bytes),
            Err(VaultError::InvalidMagic(*b"BAD!"))
        );

        bytes[..4].copy_from_slice(b"SWV2");
        assert_eq!(
            SwvHeader::decode(&bytes),
            Err(VaultError::NewerSegment('2'))
        );

        let mut bad_kind = SwvHeader::new(SegmentKind::Bars1d, 2, 0, 42, 7).encode();
        bad_kind[4] = 99;
        assert_eq!(
            SwvHeader::decode(&bad_kind),
            Err(VaultError::UnknownSegmentKind(99))
        );

        let mut bad_price_scale = SwvHeader::new(SegmentKind::Bars1m, 2, 0, 42, 7).encode();
        bad_price_scale[5] = 29;
        assert_eq!(
            SwvHeader::decode(&bad_price_scale),
            Err(VaultError::InvalidScale {
                field: "price_scale",
                scale: 29,
            })
        );

        let mut bad_qty_scale = SwvHeader::new(SegmentKind::BookL2, 2, 0, 42, 7).encode();
        bad_qty_scale[6] = 29;
        assert_eq!(
            SwvHeader::decode(&bad_qty_scale),
            Err(VaultError::InvalidScale {
                field: "qty_scale",
                scale: 29,
            })
        );
    }

    #[test]
    fn swv_header_ignores_reserved_bytes_on_decode() {
        let mut bytes = SwvHeader::new(SegmentKind::Ticks, 4, 2, 10, 123).encode();
        assert_eq!(bytes[7], 0);
        assert!(bytes[20..32].iter().all(|&b| b == 0));
        bytes[7] = 0xAA;
        bytes[20] = 0x55;
        let decoded = SwvHeader::decode(&bytes).unwrap();
        assert_eq!(decoded.record_count, 10);
        assert_eq!(decoded.crc32, 123);
    }

    #[test]
    fn swv_header_validates_try_new_and_decode_slice() {
        assert!(matches!(
            SwvHeader::try_new(SegmentKind::Ticks, 29, 0, 1, 0),
            Err(VaultError::InvalidScale {
                field: "price_scale",
                scale: 29
            })
        ));
        assert_eq!(
            SwvHeader::decode_slice(&[0_u8; 10]),
            Err(VaultError::Truncated(10))
        );
    }
}
