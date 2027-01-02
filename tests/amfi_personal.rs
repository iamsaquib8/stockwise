//! Integration tests for experimental `--features personal` AMFI mutual fund gating.

#![cfg(feature = "personal")]

use serde_json::Value;
use std::path::PathBuf;
use std::process::Command;

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("stockwise-amfi-cli-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

#[test]
fn order_and_run_reject_amfi_symbols_as_invalid() {
    let data = scratch_dir("reject");
    let cases = [
        &["--json", "order", "buy", "AMFI:120503", "10", "--dry-run"][..],
        &[
            "--json",
            "run",
            "sma-cross",
            "--symbols",
            "AMFI:120503",
            "--once",
        ][..],
    ];
    for args in cases {
        let out = Command::new(env!("CARGO_BIN_EXE_stockwise"))
            .args(args)
            .current_dir(&data)
            .env("STOCKWISE_DATA_DIR", &data)
            .output()
            .expect("run stockwise");
        assert!(!out.status.success(), "{args:?} unexpectedly succeeded");
        let stderr = String::from_utf8(out.stderr).expect("utf-8 stderr");
        let json: Value = serde_json::from_str(&stderr)
            .unwrap_or_else(|e| panic!("expected JSON error for {args:?}, got {stderr:?}: {e}"));
        assert_eq!(json["error"]["code"], "invalid_input", "{json}");
        let msg = json["error"]["message"].as_str().unwrap_or_default();
        assert!(msg.contains("AMFI"), "{msg}");
        assert!(msg.contains("mutual fund"), "{msg}");
    }
    let _ = std::fs::remove_dir_all(&data);
}

#[test]
fn order_and_run_still_reject_amfi_when_vault_history_is_present() {
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use stockwise_types::{Bar, InstrumentId, Price, QuoteUnit};
    use stockwise_vault::{SegmentKind, Vault};

    let data = scratch_dir("reject-with-vault");
    let vault_dir = data.join("vault");
    let vault = Vault::open(&vault_dir).expect("open vault");
    let id: InstrumentId = "AMFI:120503".parse().expect("id");
    let unit = QuoteUnit::from_feed("INR").expect("unit");
    let px = Price::try_new(dec!(105.4321)).expect("px");
    let ts_ns = 1_767_202_200_000_000_000_i64; // 2025-12-31 17:30 UTC
    vault
        .write_bars(
            &id,
            SegmentKind::Bars1d,
            &[Bar {
                instrument: id.clone().with_unit(unit),
                open_ts_ns: ts_ns,
                close_ts_ns: ts_ns,
                open: px,
                high: px,
                low: px,
                close: px,
                volume: Decimal::ZERO,
            }],
        )
        .expect("write AMFI vault bar");

    // Verify 4-dp Decimal round-trip from Bars1d with SCHEMA_VERSION = 1.
    let read_back = vault
        .read_bars(&id, SegmentKind::Bars1d, i64::MIN, i64::MAX)
        .expect("read back");
    assert_eq!(read_back.len(), 1);
    assert_eq!(read_back[0].close.as_decimal(), dec!(105.4321));
    assert_eq!(read_back[0].volume, Decimal::ZERO);

    let cases = [
        &["--json", "order", "buy", "AMFI:120503", "10", "--dry-run"][..],
        &[
            "--json",
            "run",
            "sma-cross",
            "--symbols",
            "AMFI:120503",
            "--once",
        ][..],
    ];
    for args in cases {
        let out = Command::new(env!("CARGO_BIN_EXE_stockwise"))
            .args(args)
            .current_dir(&data)
            .env("STOCKWISE_DATA_DIR", &data)
            .output()
            .expect("run stockwise");
        assert!(!out.status.success(), "{args:?} unexpectedly succeeded");
        let stderr = String::from_utf8(out.stderr).expect("utf-8 stderr");
        let json: Value = serde_json::from_str(&stderr)
            .unwrap_or_else(|e| panic!("expected JSON error for {args:?}, got {stderr:?}: {e}"));
        assert_eq!(json["error"]["code"], "invalid_input", "{json}");
    }

    // `ensure_bookable` also refuses AMFI even when history exists.
    assert!(
        stockwise_venues::ensure_bookable(
            &id,
            stockwise_types::Side::Buy,
            stockwise_types::Qty::new(dec!(1)),
            &[],
        )
        .is_err()
    );

    let _ = std::fs::remove_dir_all(&data);
}
