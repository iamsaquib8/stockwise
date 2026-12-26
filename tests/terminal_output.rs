//! The built binary never prints control characters it was handed as data.
#![cfg(unix)]

use std::process::Command;

#[test]
fn errors_lose_control_characters_and_keep_unicode() {
    let home = std::env::temp_dir().join(format!("stockwise-terminal-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_stockwise"))
            .args(args)
            .current_dir(&home)
            .env("HOME", &home)
            .env_remove("STOCKWISE_DATA_DIR")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .output()
            .unwrap();
        assert!(!out.status.success());
        String::from_utf8(out.stderr).unwrap()
    };
    let id = "\u{1b}]52;c;aGk=\u{7}ordér-₹-注文\u{9b}2J\r";

    let human = run(&["order", "cancel", id]);
    assert!(human.contains("]52;c;aGk=ordér-₹-注文2J"), "{human:?}");
    assert!(
        human.chars().all(|c| !c.is_control() || c == '\n'),
        "{human:?}"
    );

    let json = run(&["--json", "order", "cancel", id]);
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    let message = value["error"]["message"].as_str().unwrap();
    assert!(message.contains("\u{1b}]52;c;aGk=\u{7}ordér"), "{json:?}");
    std::fs::remove_dir_all(&home).unwrap();
}
