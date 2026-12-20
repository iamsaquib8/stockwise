//! Local chunked binary `.swv` market-data vault and SQLite WAL catalog for StockWise.

use serde::{Deserialize, Serialize};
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

/// Typed error boundary for `.swv` vault segment parsing and validation.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum VaultError {
    /// Segment header magic did not match [`SWV_MAGIC`].
    #[error("invalid SWV magic bytes: expected {SWV_MAGIC:?}, got {0:?}")]
    InvalidMagic([u8; 4]),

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

    /// Header buffer was shorter than [`SWV_HEADER_LEN`].
    #[error("truncated SWV header: expected {SWV_HEADER_LEN} bytes, got {0}")]
    Truncated(usize),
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
        if self.magic != SWV_MAGIC {
            return Err(VaultError::InvalidMagic(self.magic));
        }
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
        if magic != SWV_MAGIC {
            return Err(VaultError::InvalidMagic(magic));
        }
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
