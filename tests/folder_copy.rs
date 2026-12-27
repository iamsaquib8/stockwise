//! `folder copy` as a program: the copy works as a folder for `--data-dir`. Offline.
#![cfg(unix)]

mod offline;

use offline::offline;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Home {
    fn new(tag: &str) -> Self {
        let name = format!("stockwise-folder-copy-{tag}-{}", std::process::id());
        let home = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        Self(home)
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
        offline(&mut command)
            .args(args)
            .current_dir(&self.0)
            .env("HOME", &self.0)
            .env_remove("STOCKWISE_DATA_DIR")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .output()
            .unwrap()
    }

    /// What a command prints, which has to work.
    fn text(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    /// A folder that `stockwise folder` names.
    fn place(&self, name: &str) -> PathBuf {
        let places = self.text(&["--json", "folder"]);
        let places: serde_json::Value = serde_json::from_str(&places).unwrap();
        places[name].as_str().unwrap().into()
    }
}

/// An account of an earlier format with holdings and orders, open in another program that writes.
fn account(path: &Path) -> rusqlite::Connection {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let db = rusqlite::Connection::open(path).unwrap();
    db.pragma_update(None, "journal_mode", "WAL").unwrap();
    db.execute_batch(include_str!(
        "../crates/stockwise-engine/tests/fixtures/paper_format_5.sql"
    ))
    .unwrap();
    db
}

#[test]
fn the_copy_shows_the_same_account() {
    let home = Home::new("same");
    let paper = home.place("paper_account");
    let open = account(&paper);
    let settings = home.place("holdings").with_file_name("config.toml");
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    std::fs::write(&settings, "currency = \"INR\"\n").unwrap();
    let copy = home.0.join("my copy");
    let copy = copy.to_str().unwrap();
    // The path can be one from the folder the command runs in.
    let said = home.text(&["folder", "copy", "my copy"]);
    assert!(said.contains(copy), "{said}");
    for part in [
        "paper account",
        "settings",
        "private data",
        "broker keys",
        "can be downloaded again",
        "`alert_webhook`",
    ] {
        assert!(said.contains(part), "{part}: {said}");
    }
    let format: i64 = rusqlite::Connection::open(format!("{copy}/paper.db"))
        .unwrap()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(format, 5, "a copy converts nothing");
    drop(open);
    let folder = home.text(&["--data-dir", copy, "folder"]);
    assert!(folder.contains("my copy/config.toml"), "{folder}");
    let status = home.text(&["order", "status"]);
    assert_eq!(home.text(&["--data-dir", copy, "order", "status"]), status);

    let again = home.run(&["--json", "folder", "copy", copy]);
    assert!(!again.status.success());
    let error = String::from_utf8(again.stderr).unwrap();
    assert!(
        error.contains("exists already") && error.contains("invalid_input"),
        "{error}"
    );
    let json = home.text(&["--json", "folder", "copy", "other", "--recorded"]);
    let json: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(json["copied"][0]["name"], "paper_account", "{json:#}");
}

/// A file in the folder a command runs in can be somebody else's, and in the copy it would be trusted.
#[test]
fn the_settings_of_the_current_folder_stay_out_and_are_named() {
    let home = Home::new("settings");
    drop(account(&home.place("paper_account")));
    std::fs::write(home.0.join("stockwise.toml"), "currency = \"INR\"\n").unwrap();
    let said = home.text(&["folder", "copy", "copy"]);
    assert!(said.contains("stockwise.toml, because"), "{said}");
    assert!(!home.0.join("copy/config.toml").exists());
}
