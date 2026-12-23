//! Messages of Yahoo Finance's public quote WebSocket, the one its website uses. It is
//! undocumented and unofficial: a JSON envelope whose `message` is base64 protobuf.
//!
//! Prices arrive as 32-bit floats. The message's price hint says how many places the listing
//! needs (2 when there is none, at least 4 below 1). A price is refused when neighbouring floats
//! at its size are further apart than one step of those places: the digits would be made up, so
//! the caller polls instead; with 2 places that happens from 131,072 upwards. An accepted price
//! is rounded to those places, or to 4 where the float still holds 4 (below 1,024), so that
//! sub-penny trades survive.

use crate::http::now_ts_ns;
use crate::traits::VenueError;
use rust_decimal::{Decimal, RoundingStrategy};
use serde_json::Value;
use stockwise_types::{InstrumentId, Price, Qty, SessionState, Tick};

/// Real messages are under 300 bytes.
const MAX_PAYLOAD_BYTES: usize = 4096;

/// A message dated further ahead than this is wrong, and would outrank every later quote.
const MAX_CLOCK_SKEW_NS: i64 = 60 * 1_000_000_000;

/// One pricing message.
#[derive(Debug)]
pub(crate) struct Pricing {
    pub(crate) symbol: String,
    price: f32,
    time_ms: i64,
    session: SessionState,
    hint: Option<i64>,
    last_size: Option<i64>,
}

fn bad(what: &str) -> VenueError {
    VenueError::Parse(format!("yahoo stream: {what}"))
}

pub(crate) fn base64(text: &str) -> Option<Vec<u8>> {
    if text.len() > MAX_PAYLOAD_BYTES * 4 / 3 + 4 {
        return None;
    }
    let text = text.trim_end_matches('=');
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut bits, mut held) = (0u32, 0u8);
    for c in text.bytes() {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        bits = (bits << 6 | u32::from(value)) & 0xFFFF;
        held += 6;
        if held >= 8 {
            held -= 8;
            out.push((bits >> held) as u8);
        }
    }
    Some(out)
}

fn varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = bytes.split_first()?;
        *bytes = rest;
        // The tenth byte has room for one bit only.
        if shift == 63 && byte > 1 {
            return None;
        }
        value |= u64::from(byte & 0x7F) << shift;
        if byte < 0x80 {
            return Some(value);
        }
    }
    None
}

fn take<'a>(bytes: &mut &'a [u8], len: usize) -> Option<&'a [u8]> {
    let (head, rest) = bytes.split_at_checked(len)?;
    *bytes = rest;
    Some(head)
}

const fn zigzag(v: u64) -> i64 {
    (v >> 1) as i64 ^ -((v & 1) as i64)
}

fn decode_payload(mut bytes: &[u8]) -> Option<Pricing> {
    let (mut symbol, mut price, mut time_ms, mut hint) = (None, None, None, None);
    let (mut last_size, mut day_volume) = (None, None);
    let mut hours = 0;
    while !bytes.is_empty() {
        let key = varint(&mut bytes)?;
        let (mut int, mut data) = (0, &[][..]);
        match key & 7 {
            0 => int = varint(&mut bytes)?,
            1 => data = take(&mut bytes, 8)?,
            2 => {
                let len = usize::try_from(varint(&mut bytes)?).ok()?;
                data = take(&mut bytes, len)?;
            }
            5 => data = take(&mut bytes, 4)?,
            _ => return None,
        }
        match (key >> 3, key & 7) {
            (1, 2) => symbol = Some(std::str::from_utf8(data).ok()?.to_string()),
            (2, 5) => price = Some(f32::from_le_bytes(data.try_into().ok()?)),
            (3, 0) => time_ms = Some(zigzag(int)),
            // An enum, so not zigzag encoded. Left out by protobuf when it is 0.
            (7, 0) => hours = int,
            (9, 0) => day_volume = Some(zigzag(int)),
            (22, 0) => last_size = Some(zigzag(int)),
            (27, 0) => hint = Some(zigzag(int)),
            (0 | 1 | 2 | 3 | 7 | 9 | 22 | 27, _) => return None,
            _ => {}
        }
    }
    Some(Pricing {
        symbol: symbol.filter(|s| !s.is_empty())?,
        price: price?,
        time_ms: time_ms?,
        session: match hours {
            0 => SessionState::PreMarket,
            1 => SessionState::Regular,
            2 => SessionState::PostMarket,
            _ => SessionState::Closed,
        },
        hint,
        // Yahoo's crypto messages repeat the day's volume here.
        last_size: last_size.filter(|size| *size >= 0 && Some(*size) != day_volume),
    })
}

/// Decode one WebSocket text message.
pub(crate) fn decode(text: &str) -> Result<Pricing, VenueError> {
    let msg: Value = serde_json::from_str(text).map_err(|_| bad("not JSON"))?;
    let encoded = msg
        .get("message")
        .and_then(Value::as_str)
        .ok_or_else(|| bad("no message field"))?;
    let bytes = base64(encoded).ok_or_else(|| bad("bad base64"))?;
    decode_payload(&bytes).ok_or_else(|| bad("bad pricing data"))
}

/// `raw` as a decimal, or `None` when a float that size cannot carry the wanted places.
fn exact_price(raw: f32, hint: Option<i64>) -> Option<Decimal> {
    let mut places = u32::try_from(hint.unwrap_or(2).clamp(0, 8)).ok()?;
    if raw < 1.0 {
        places = places.max(4);
    }
    let spacing = f64::from(raw.next_up()) - f64::from(raw);
    if spacing >= 10f64.powi(-i32::try_from(places).ok()?) {
        return None;
    }
    if spacing < 1e-4 {
        places = places.max(4);
    }
    let price = Decimal::from_f32_retain(raw)?
        .round_dp_with_strategy(places, RoundingStrategy::MidpointAwayFromZero)
        .normalize();
    (price > Decimal::ZERO).then_some(price)
}

impl Pricing {
    /// The quote, stamped with Yahoo's own time, or `None` when the price is not precise
    /// enough to use. Size is the last trade's, or zero when the message has none; the day's
    /// volume is a different figure and is not put there.
    pub(crate) fn tick(&self, instrument: &InstrumentId) -> Result<Option<Tick>, VenueError> {
        if !self.price.is_finite() || self.price <= 0.0 {
            return Err(bad("price is not a positive number"));
        }
        let ts_ns = self
            .time_ms
            .checked_mul(1_000_000)
            .filter(|ts| *ts > 0 && *ts <= now_ts_ns().saturating_add(MAX_CLOCK_SKEW_NS))
            .ok_or_else(|| bad("impossible quote time"))?;
        let Some(price) = exact_price(self.price, self.hint) else {
            return Ok(None);
        };
        Ok(Some(Tick {
            instrument: instrument.clone(),
            ts_ns,
            last: Price::try_new(price).map_err(|e| bad(&e.to_string()))?,
            size: Qty::new(Decimal::from(self.last_size.unwrap_or(0))),
            bid: None,
            ask: None,
            session: self.session,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    // Recorded from the live feed: a pre-market share, a sub-dollar share, a closed Indian
    // market and an index.
    const AAPL: &str = r#"{"type":"pricing","message":"CgRBQVBMFeG6q0MY0JPv4dNoKgNOTVMwCDgARSIR2T5lAJm5P9gBBPUCAJm5P/0CIhHZPg=="}"#;
    const PLUG: &str = r#"{"type":"pricing","message":"CgRQTFVHFciYiz8YkK774dNoKgNOQ00wCDgARf3/J8BlQNjwvNgBCPUCQNjwvP0C/f8nwA=="}"#;
    const RELIANCE: &str = r#"{"type":"pricing","message":"CgtSRUxJQU5DRS5OUxUAYJpEGOC/0dPTaCIDSU5SKgNOU0kwCDgBRUrDJb1lAAAAv9gBBPUCAAAAv/0CSsMlvQ=="}"#;
    // Regular hours: a trade of 100 shares on a day volume of 497002.
    const AAPL_OPEN: &str = r#"{"type":"pricing","message":"CgRBQVBMFZqBrEMYgPnF4tNoKgNOTVMwCDgBRf29YD9I1NU8VSmErENdAICsQ2UAKUBAsAHIAdgBBPUCAClAQP0C/b1gPw=="}"#;
    const DJI: &str = r#"{"type":"pricing","message":"CgReREpJFdSHQkcYsNT9qNNoKgNESkkwCTgBRSqV6D5lADNhQ70BYatBR80BQDRDR9gBBPUCADNhQ/0CKpXoPg=="}"#;

    fn id(raw: &str) -> InstrumentId {
        raw.parse().unwrap()
    }

    fn tick(text: &str) -> Tick {
        decode(text).unwrap().tick(&id("X")).unwrap().unwrap()
    }

    #[test]
    fn recorded_messages_decode_to_exact_prices() {
        let aapl = decode(AAPL).unwrap();
        assert_eq!(aapl.symbol, "AAPL");
        let aapl = tick(AAPL);
        assert_eq!(aapl.last.as_decimal(), dec!(343.46));
        assert_eq!(aapl.ts_ns, 1_797_949_089_000_000_000);
        assert_eq!(aapl.session, SessionState::PreMarket);
        assert_eq!(aapl.size.as_decimal(), Decimal::ZERO);
        let open = tick(AAPL_OPEN);
        assert_eq!(open.last.as_decimal(), dec!(345.0125));
        assert_eq!(open.size.as_decimal(), dec!(100));
        assert_eq!(open.session, SessionState::Regular);
        assert_eq!(tick(PLUG).last.as_decimal(), dec!(1.0906));
        let reliance = tick(RELIANCE);
        assert_eq!(reliance.last.as_decimal(), dec!(1235));
        assert_eq!(reliance.session, SessionState::Regular);
        assert_eq!(tick(DJI).last.as_decimal(), dec!(49799.83));
    }

    #[test]
    fn floats_become_clean_decimals_or_nothing() {
        // The float nearest to 343.56.
        assert_eq!(exact_price(343.56, Some(2)), Some(dec!(343.56)));
        assert_eq!(exact_price(343.56, None), Some(dec!(343.56)));
        assert_eq!(exact_price(0.1234, Some(2)), Some(dec!(0.1234)));
        // A sub-penny trade keeps its digits; a high price has only the hinted places.
        assert_eq!(exact_price(134.8614, Some(2)), Some(dec!(134.8614)));
        assert_eq!(exact_price(49_799.83, Some(2)), Some(dec!(49799.83)));
        assert_eq!(
            exact_price(131_072.0_f32.next_down(), Some(2)),
            Some(dec!(131071.99))
        );
        // Neighbouring floats are 1/64 apart from here, so cents are lost.
        assert_eq!(exact_price(131_072.0, Some(2)), None);
        assert_eq!(exact_price(868_527.1, Some(2)), None);
        assert_eq!(exact_price(0.000_01, Some(2)), None);
        // Every cent in a normal share's range survives the round trip.
        for cents in (100..2_000_000i64).step_by(7) {
            let want = Decimal::new(cents, 2);
            let raw: f32 = want.to_string().parse().unwrap();
            assert_eq!(exact_price(raw, Some(2)), Some(want.normalize()), "{want}");
        }
    }

    #[test]
    fn broken_input_is_rejected_without_panicking() {
        let full = base64("CgRBQVBMFeG6q0MY0JPv4dNoKgNOTVMwCDgARSIR2T4=").unwrap();
        for len in 0..full.len() {
            let _ = decode_payload(&full[..len]);
        }
        assert!(decode_payload(&full[..8]).is_none());
        // Pseudo-random bytes, fixed seed.
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        for round in 0..20_000usize {
            let noise: Vec<u8> = (0..round % 64)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    seed as u8
                })
                .collect();
            let _ = decode_payload(&noise);
            let mut damaged = full.clone();
            damaged[round % full.len()] ^= (seed >> 8) as u8;
            if let Some(p) = decode_payload(&damaged) {
                let _ = p.tick(&id("X"));
            }
        }
        // Over-long varint, length past the end, field number 0, group wire type.
        for bad in [
            &[0xFF; 11][..],
            &[0x0A, 0xFF, 0xFF, 0xFF, 0xFF, 0x0F],
            &[0x00, 0x00],
            &[0x0B],
        ] {
            assert!(decode_payload(bad).is_none(), "{bad:?}");
        }
        for bad in ["x", "{}", r#"{"message":"!!"}"#, r#"{"message":""}"#] {
            assert!(decode(bad).is_err(), "{bad}");
        }
        let huge = format!(r#"{{"message":"{}"}}"#, "A".repeat(10_000));
        assert!(decode(&huge).is_err());
    }

    #[test]
    fn non_finite_prices_and_future_times_are_rejected() {
        let mut p = decode(AAPL).unwrap();
        for price in [f32::NAN, f32::INFINITY, -1.0, 0.0] {
            p.price = price;
            assert!(p.tick(&id("AAPL")).is_err(), "{price}");
        }
        p.price = 1.5;
        for time_ms in [0, -5, i64::MAX, now_ts_ns() / 1_000_000 + 3_600_000] {
            p.time_ms = time_ms;
            assert!(p.tick(&id("AAPL")).is_err(), "{time_ms}");
        }
    }
}
