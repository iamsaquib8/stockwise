//! What a command says when it changes the format of the paper account.
#![cfg(unix)]

use rusqlite::Connection;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const OLD: &str = include_str!("../crates/stockwise-engine/tests/fixtures/paper_format_5.sql");

struct Home(PathBuf);

impl Home {
    fn new(tag: &str) -> Self {
        let name = format!("stockwise-account-copy-{tag}-{}", std::process::id());
        let home = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        Self(home)
    }

    fn data(&self) -> PathBuf {
        let macos = cfg!(target_os = "macos").then_some("Library/Application Support");
        self.0
            .join(macos.unwrap_or(".local/share"))
            .join("stockwise")
    }

    /// `order status`, which asks no market while no order waits.
    fn status(&self, json: bool) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
        if json {
            command.arg("--json");
        }
        command
            .args(["order", "status"])
            .current_dir(&self.0)
            .env("HOME", &self.0)
            .env_remove("STOCKWISE_DATA_DIR")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .output()
            .unwrap()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn old_account(folder: &Path) {
    std::fs::create_dir_all(folder).unwrap();
    let db = Connection::open(folder.join("paper.db")).unwrap();
    // Without holdings and waiting orders nothing has to be asked online.
    db.execute_batch(&format!(
        "PRAGMA journal_mode = WAL; {OLD} DELETE FROM orders; DELETE FROM fills;"
    ))
    .unwrap();
}

#[test]
fn a_command_names_the_copy_once_and_beside_the_json() {
    let home = Home::new("once");
    old_account(&home.data());
    let first = home.status(true);
    assert!(first.status.success(), "{first:?}");
    serde_json::from_slice::<serde_json::Value>(&first.stdout).unwrap();
    let said = String::from_utf8(first.stderr).unwrap();
    let copy = home.data().join("paper-format-5-");
    assert_eq!(said.matches(copy.to_str().unwrap()).count(), 1, "{said}");
    assert!(
        said.starts_with("note: the paper account changed"),
        "{said}"
    );
    let next = home.status(false);
    assert!(next.status.success(), "{next:?}");
    assert_eq!(String::from_utf8(next.stderr).unwrap(), "");
}

#[test]
fn a_command_that_cannot_save_the_copy_fails_and_says_why() {
    use std::os::unix::fs::PermissionsExt;
    let home = Home::new("fails");
    let folder = home.data();
    old_account(&folder);
    let mode = |mode| std::fs::set_permissions(&folder, PermissionsExt::from_mode(mode)).unwrap();
    mode(0o500);
    let superuser = std::fs::write(folder.join("probe"), "").is_ok();
    let out = home.status(true);
    mode(0o700);
    if superuser {
        return;
    }
    assert!(!out.status.success());
    let said = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
    assert!(said.contains(r#""code":"io""#), "{said}");
    assert!(said.contains("The paper account was not changed"), "{said}");
    let db = Connection::open(folder.join("paper.db")).unwrap();
    let format: i64 = db
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(format, 5);
}
