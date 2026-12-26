//! A price is saved as a whole number with a fixed number of decimals, which has to fit for the most
//! expensive price of a month and the one with the most decimals.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::path::PathBuf;
use stockwise_types::{Bar, InstrumentId, Price, Qty, SessionState, Tick};
use stockwise_vault::{SegmentKind, Vault};

const DAY_NS: i64 = 86_400 * 1_000_000_000;
/// 1 October 2024.
const OCTOBER: i64 = 19_997 * DAY_NS;
const D1: SegmentKind = SegmentKind::Bars1d;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let name = format!("stockwise-expensive-{tag}-{}", std::process::id());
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

fn id() -> InstrumentId {
    "ELCIDIN.BO".parse().unwrap()
}

fn px(value: Decimal) -> Price {
    Price::try_new(value).unwrap()
}

/// A bar of `day`, counted from 1 October 2024, with one price.
fn bar(day: i64, price: Decimal) -> Bar {
    let open_ts_ns = OCTOBER + day * DAY_NS;
    Bar {
        instrument: id(),
        open_ts_ns,
        close_ts_ns: open_ts_ns + DAY_NS - 1,
        open: px(price),
        high: px(price),
        low: px(price),
        close: px(price),
        volume: dec!(1),
    }
}

fn saved(vault: &Vault) -> Vec<Decimal> {
    let bars = vault.read_bars(&id(), D1, i64::MIN, i64::MAX).unwrap();
    bars.iter().map(|b| b.close.as_decimal()).collect()
}

/// Elcid Investments rose from 3 to 225,000 rupees in one day in October 2024.
#[test]
fn a_price_of_225_000_is_saved_beside_one_with_16_decimals() {
    let dir = TempDir::new("bars");
    let vault = Vault::open(&dir.0).unwrap();
    let long = dec!(2.0999999046325684);
    let bars = [
        bar(0, long),
        bar(28, dec!(225000)),
        bar(29, dec!(236250.0625)),
    ];
    vault.write_bars(&id(), D1, &bars).unwrap();
    // 13 decimals are the most that fit.
    assert_eq!(
        saved(&vault),
        [dec!(2.0999999046326), dec!(225000), dec!(236250.0625)]
    );
    // Saving the same again changes nothing.
    vault.write_bars(&id(), D1, &bars).unwrap();
    assert_eq!(saved(&vault).len(), 3);
    assert_eq!(saved(&vault)[0], dec!(2.0999999046326));
}

#[test]
fn recorded_quotes_of_an_expensive_share_are_saved_too() {
    let dir = TempDir::new("ticks");
    let vault = Vault::open(&dir.0).unwrap();
    let tick = Tick {
        instrument: id(),
        ts_ns: OCTOBER,
        last: px(dec!(225000)),
        size: Qty::new(dec!(1)),
        bid: Some(px(dec!(224999.1234567890123456))),
        ask: Some(px(dec!(225000.5))),
        session: SessionState::Regular,
    };
    vault.write_ticks(&id(), &[tick]).unwrap();
    let ticks = vault.read_ticks(&id(), i64::MIN, i64::MAX).unwrap();
    assert_eq!(ticks[0].last.as_decimal(), dec!(225000));
    assert_eq!(
        ticks[0].bid.unwrap().as_decimal(),
        dec!(224999.1234567890123)
    );
}

#[test]
fn at_least_four_decimals_are_kept_or_nothing_is_saved() {
    let dir = TempDir::new("least");
    let vault = Vault::open(&dir.0).unwrap();
    // The most that fits with four decimals.
    let most = dec!(922337203685477.5807);
    let bars = [bar(0, dec!(1.00004999)), bar(1, most)];
    vault.write_bars(&id(), D1, &bars).unwrap();
    assert_eq!(saved(&vault), [dec!(1.0000), most]);

    let too_much = [bar(2, most + dec!(0.0001))];
    let error = vault.write_bars(&id(), D1, &too_much).unwrap_err();
    assert!(error.to_string().contains("integer overflow"), "{error}");
    assert_eq!(saved(&vault).len(), 2);
}

/// The file was written by the version before this change.
#[test]
fn a_file_that_is_already_saved_reads_as_before_and_is_written_the_same() {
    let dir = TempDir::new("before");
    let vault = Vault::open(&dir.0).unwrap();
    let bars = [
        bar(0, dec!(2.0999999046325684)),
        bar(1, dec!(98.123456789012345)),
        bar(2, dec!(922)),
    ];
    let written = vault.write_bars(&id(), D1, &bars).unwrap();
    let file = std::fs::read(dir.0.join(&written[0].rel_path)).unwrap();
    let hex: String = file.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(hex, include_str!("fixtures/before_540.hex").trim());
    assert_eq!(saved(&vault), bars.map(|b| b.close.as_decimal()));

    // Another month has its own decimals.
    vault
        .write_bars(
            &id(),
            D1,
            &[bar(40, dec!(225000)), bar(41, dec!(2.0999999046325684))],
        )
        .unwrap();
    let after = std::fs::read(dir.0.join(&written[0].rel_path)).unwrap();
    assert_eq!(file, after);
}
