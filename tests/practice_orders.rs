//! `order confirm` as a program: without a terminal it asks nobody and sends nothing.

use std::path::Path;
use std::process::{Command, Output, Stdio};

fn confirm(home: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
    command.current_dir(home).env("HOME", home);
    for name in [
        "XDG_DATA_HOME",
        "XDG_CONFIG_HOME",
        "LOCALAPPDATA",
        "APPDATA",
        "STOCKWISE_DATA_DIR",
    ] {
        command.env_remove(name);
    }
    command.args(["order", "confirm"]).args(args);
    command.stdin(Stdio::null()).output().unwrap()
}

#[test]
fn it_is_off_by_default_and_needs_a_terminal() {
    let home = std::env::temp_dir().join(format!("stockwise-practice-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let refused = |args: &[&str], why: &str| {
        let out = confirm(&home, args);
        let text = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(
            !out.status.success() && text.contains(why),
            "{args:?}: {text}"
        );
    };
    refused(&["order1"], "are turned off");
    let on = home.join("stockwise.toml");
    std::fs::write(&on, "[practice_orders]\nalpaca = true\n").unwrap();
    refused(&["order1"], "only a person at a terminal");
    refused(&["order1", "--json"], "no --json");
    refused(&["order1", "--yes"], "unexpected argument");
    let list = confirm(&home, &[]);
    assert!(String::from_utf8_lossy(&list.stdout).contains("No order waits"));
    std::fs::remove_dir_all(&home).unwrap();
}
