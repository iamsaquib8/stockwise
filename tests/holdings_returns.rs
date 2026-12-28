//! `stockwise holdings returns` and `stockwise report` as a program. All offline: every case ends before a price is needed.
#![cfg(unix)]

use std::process::{Command, Output};

fn run(tag: &str, args: &[&str]) -> Output {
    let home = std::env::temp_dir().join(format!("stockwise-returns-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_stockwise"))
        .args(args)
        .current_dir(&home)
        .env("HOME", &home)
        .env_remove("STOCKWISE_DATA_DIR")
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .unwrap();
    assert_eq!(std::fs::read_dir(&home).unwrap().count(), 0, "left a file");
    std::fs::remove_dir_all(&home).unwrap();
    out
}

#[test]
fn without_saved_trades_it_says_what_to_do_first() {
    let out = run("none", &["--json", "holdings", "returns"]);
    let err: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(err["error"]["code"], "invalid_input");
    let message = err["error"]["message"].as_str().unwrap();
    assert!(message.contains("no trades are saved"), "{message}");
    assert!(!out.status.success());
}

#[test]
fn what_it_cannot_do_is_refused_before_anything_is_read() {
    for (tag, args, want) in [
        ("csv", &["--csv", "holdings", "returns"][..], "--json"),
        (
            "date",
            &["holdings", "returns", "--to", "March"],
            "2026-12-31",
        ),
        (
            "from-date",
            &["holdings", "returns", "--from", "April"],
            "2026-04-01",
        ),
    ] {
        let out = run(tag, args);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && err.contains(want), "{err}");
    }
}

#[test]
fn a_report_with_nothing_in_it_is_still_a_private_page() {
    use std::os::unix::fs::PermissionsExt;
    let home = std::env::temp_dir().join(format!("stockwise-report-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_stockwise"))
        .args(["report", "--month", "2026-11", "--no-open"])
        .current_dir(&home)
        .env("HOME", &home)
        .env_remove("STOCKWISE_DATA_DIR")
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{out:?}");
    let page = text.lines().find_map(|l| l.strip_prefix("Page: ")).unwrap();
    assert!(page.ends_with("stockwise/reports/2026-11.html"), "{page}");
    let mode = std::fs::metadata(page).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    // Nothing in the current folder but the folders of the settings and the data.
    let here = std::fs::read_dir(&home).unwrap();
    let here: Vec<_> = here.map(|e| e.unwrap().file_name()).collect();
    assert!(
        here.iter().all(|n| n == "Library" || n == ".local"),
        "{here:?}"
    );
    std::fs::remove_dir_all(&home).unwrap();
}
