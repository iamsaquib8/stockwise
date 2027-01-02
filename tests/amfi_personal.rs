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
