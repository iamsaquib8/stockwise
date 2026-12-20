//! Pure-Rust IEEE CRC-32/ISO-HDLC checksum implementation.
//!
//! Uses reflected polynomial `0xEDB8_8320`, initial register `0xFFFF_FFFF`,
//! and final XOR `0xFFFF_FFFF` (standard test vector `"123456789" -> 0xCBF4_3926`).

/// Reflected IEEE CRC-32 polynomial (`0xEDB8_8320`).
pub const IEEE_POLY: u32 = 0xEDB8_8320;

const fn build_table() -> [u32; 256] {
    let mut table = [0_u32; 256];
    let mut i = 0_usize;
    while i < 256 {
        let mut c = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if c & 1 != 0 {
                c = (c >> 1) ^ IEEE_POLY;
            } else {
                c >>= 1;
            }
            bit += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

const CRC32_TABLE: [u32; 256] = build_table();

/// Streaming IEEE CRC-32/ISO-HDLC hasher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Crc32 {
    state: u32,
}

impl Default for Crc32 {
    fn default() -> Self {
        Self::new()
    }
}

impl Crc32 {
    /// Create a new hasher initialized to `0xFFFF_FFFF`.
    #[must_use]
    pub const fn new() -> Self {
        Self { state: 0xFFFF_FFFF }
    }

    /// Feed additional bytes into the checksum.
    pub fn update(&mut self, bytes: &[u8]) {
        let mut state = self.state;
        for &byte in bytes {
            let idx = ((state ^ u32::from(byte)) & 0xFF) as usize;
            state = (state >> 8) ^ CRC32_TABLE[idx];
        }
        self.state = state;
    }

    /// Finalize and return the IEEE CRC-32 digest.
    #[must_use]
    pub const fn finalize(self) -> u32 {
        !self.state
    }
}

/// Compute the IEEE CRC-32/ISO-HDLC checksum of `bytes`.
#[must_use]
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut hasher = Crc32::new();
    hasher.update(bytes);
    hasher.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_standard_ieee_test_vectors() {
        assert_eq!(crc32(b""), 0x0000_0000);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b"a"), 0xE8B7_BE43);
        assert_eq!(crc32(b"abc"), 0x3524_41C2);
    }

    #[test]
    fn crc32_streaming_matches_one_shot_and_detects_bit_flip() {
        let data = b"123456789";
        let mut hasher = Crc32::new();
        hasher.update(&data[..3]);
        hasher.update(&data[3..6]);
        hasher.update(&data[6..]);
        assert_eq!(hasher.finalize(), 0xCBF4_3926);

        let mut flipped = *data;
        flipped[4] ^= 0x01;
        assert_ne!(crc32(&flipped), 0xCBF4_3926);
    }
}
