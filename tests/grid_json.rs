//! Offline CLI contract tests for `stockwise --json backtest --grid`.

use serde_json::Value;
use std::path::PathBuf;
use std::process::{Command, Output};

/// 2023-01-01 in days since epoch.
const FIRST_DAY: i64 = 19_358;

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("stockwise-grid-json-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
        for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"] {
            command
                .env_remove(name)
                .env_remove(name.to_ascii_lowercase());
        }
        command
            .args(args)
            .current_dir(&self.0)
            .env("STOCKWISE_DATA_DIR", &self.0)
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .output()
            .unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn synthetic_csv(days: i64) -> String {
    let mut text = String::from("Date,Open,High,Low,Close,Volume\n");
    for i in 0..days {
        let t = i as f64;
        let wave = if (i / 45) % 2 == 0 {
            18.0 * (t * 0.14).sin() + 6.0 * (t * 0.43).cos()
        } else {
            14.0 * (t * 0.55).sin() - 10.0 * (t * 0.21).cos()
        };
        let px = (100.0 + wave).max(10.0);
        let secs = (FIRST_DAY + i) * 86_400;
        let date = chrono::DateTime::from_timestamp(secs, 0)
            .unwrap()
            .format("%Y-%m-%d");
        text.push_str(&format!(
            "{date},{px:.2},{:.2},{:.2},{px:.2},1000000\n",
            px + 1.0,
            (px - 1.0).max(1.0)
        ));
    }
    text
}

#[test]
fn json_grid_max_pbo_rejection_emits_single_json_stdout_and_error_stderr() {
    let scratch = Scratch::new("reject");
    let csv_path = scratch.0.join("aapl.csv");
    std::fs::write(&csv_path, synthetic_csv(320)).unwrap();

    let import = scratch.run(&[
        "vault",
        "import",
        "AAPL",
        csv_path.to_str().unwrap(),
        "--split-adjusted",
        "yes",
    ]);
    assert!(
        import.status.success(),
        "import failed: {}",
        String::from_utf8_lossy(&import.stderr)
    );

    let report_path = scratch.0.join("grid.html");
    let out = scratch.run(&[
        "--json",
        "backtest",
        "sma-cross",
        "--own-prices",
        "--symbols",
        "AAPL",
        "--grid",
        "fast=5,10,15;slow=25,40,60",
        "--max-pbo",
        "0.0",
        "--report",
        report_path.to_str().unwrap(),
    ]);

    assert!(
        !out.status.success(),
        "expected non-zero exit on --max-pbo rejection"
    );
    assert!(
        report_path.exists(),
        "expected HTML report file to be written"
    );

    let stdout = String::from_utf8(out.stdout).unwrap();
    let parsed_stdout: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("invalid JSON stdout: {e}\n{stdout}"));
    assert_eq!(parsed_stdout["rejected"], Value::Bool(true));
    assert!(parsed_stdout["rejection_reason"].is_string());

    let stderr = String::from_utf8(out.stderr).unwrap();
    let parsed_stderr: Value = serde_json::from_str(&stderr)
        .unwrap_or_else(|e| panic!("invalid JSON stderr: {e}\n{stderr}"));
    assert_eq!(parsed_stderr["error"]["code"], "rejected");
    assert!(!stderr.contains("saved grid report"));

    // Invalid --grid should still report `invalid_input` through the typed EngineError chain.
    let bad = scratch.run(&[
        "--json",
        "backtest",
        "sma-cross",
        "--own-prices",
        "--symbols",
        "AAPL",
        "--grid",
        "bogus=1,2",
    ]);
    assert!(!bad.status.success());
    let bad_stderr = String::from_utf8(bad.stderr).unwrap();
    let parsed_bad: Value = serde_json::from_str(&bad_stderr)
        .unwrap_or_else(|e| panic!("invalid JSON stderr: {e}\n{bad_stderr}"));
    assert_eq!(parsed_bad["error"]["code"], "invalid_input");
}
