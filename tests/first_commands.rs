//! What a new user sees from the first commands they try. All offline.
#![cfg(unix)]

use std::process::{Command, Output, Stdio};

fn home(name: &str) -> std::path::PathBuf {
    let home = std::env::temp_dir().join(format!("stockwise-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    home
}

fn command(home: &std::path::Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
    command
        .args(args)
        .current_dir(home)
        .env("HOME", home)
        .env_remove("STOCKWISE_DATA_DIR")
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_CONFIG_HOME");
    command
}

#[test]
fn closed_output_ends_quietly() {
    let home = home("pipe");
    for args in [
        &["--csv", "vault", "ls"][..],
        &["vault", "ls"],
        &["--json", "venue", "ls"],
    ] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let out: Output = command(&home, args)
            .stdout(writer)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
            .wait_with_output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {err}");
        assert!(err.is_empty(), "{args:?}: {err}");
    }
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn the_exchanges_own_files_are_off() {
    let home = home("exchange-files");
    for args in [
        &["vault", "pull", "RELIANCE.NS", "--source", "nse"][..],
        &["vault", "pull", "RELIANCE.NS", "--source", "bse"],
        &["vault", "pull", "--market", "nse"],
        &["vault", "pull", "NSE-RAW:RELIANCE.NS"],
        &[
            "backtest",
            "sma-cross",
            "--symbols",
            "RELIANCE.NS",
            "--source",
            "nse",
        ],
    ] {
        let out = command(&home, args).output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?}");
        assert!(err.contains("are off in this version"), "{args:?}: {err}");
        assert!(err.contains("stockwise vault pull RELIANCE.NS`"), "{err}");
        assert_eq!(err.trim().lines().count(), 1, "{err}");
        let vaults = ["Library/Application Support", ".local/share"];
        let files = vaults.map(|v| home.join(v).join("stockwise/vault/bhavcopy"));
        assert!(files.iter().all(|f| !f.exists()), "{args:?}");
    }
    for args in [&["vault", "pull", "--help"][..], &["backtest", "--help"]] {
        let out = command(&home, args).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            !text.contains("--source") && !text.contains("--market"),
            "{text}"
        );
    }
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn previews_carry_no_internal_labels() {
    let home = home("labels");
    let out = command(
        &home,
        &["order", "buy", "AAPL", "1", "--limit", "100", "--dry-run"],
    )
    .output()
    .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{out:?}");
    assert!(
        text.starts_with("[validated] BUY 1 AUTO:AAPL @ 100"),
        "{text}"
    );
    assert!(!text.to_lowercase().contains("phase"), "{text}");
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn a_dry_run_sell_of_nothing_held_says_it_would_short() {
    let home = home("short");
    let out = command(
        &home,
        &["order", "sell", "TSLA", "1", "--limit", "100", "--dry-run"],
    )
    .output()
    .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{out:?}");
    assert!(err.contains("would open a short position"), "{err}");
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn signal_check_needs_shares() {
    let home = home("signal-shares");
    let out = command(&home, &["signal", "check", "sma-cross"])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert!(err.contains("--symbols") && err.contains("--group") && err.contains("--file"));
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn a_basket_has_no_signal() {
    let home = home("signal-basket");
    let basket = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/examples/strategies/momentum_basket.toml"
    );
    let args = ["signal", "check", basket, "--symbols", "AAPL,MSFT"];
    let out = command(&home, &args).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    let why = "a basket compares shares with each other, so it has no signal for one share; \
               use `stockwise screen check` to see what it would choose, or `stockwise backtest`";
    assert!(err.contains(why), "{err}");
    std::fs::remove_dir_all(&home).unwrap();
}
