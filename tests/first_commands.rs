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
