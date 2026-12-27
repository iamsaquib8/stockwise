//! `signal list` and the messages of `signal check` of the real program. Offline, with made-up signals
//! and a target on this computer.
#![cfg(unix)]

mod offline;

use offline::offline;
use rust_decimal::Decimal;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Command, Output};
use stockwise_engine::{Answer, LogEntry, SignalLog, resolve_strategy_spec};
use stockwise_types::Qty;

struct Folder(PathBuf);

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Folder {
    fn new(tag: &str) -> Self {
        let name = format!("stockwise-list-{tag}-{}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(folder.join("data")).unwrap();
        Self(folder)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
        command
            .args(args)
            .current_dir(&self.0)
            .env("HOME", &self.0)
            .env("STOCKWISE_DATA_DIR", self.0.join("data"))
            // CI forces colour for the whole test run.
            .env_remove("CLICOLOR_FORCE")
            .env("NO_COLOR", "1");
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    /// Save an answer of `sma-cross` for each of `days`.
    fn save(&self, days: &[(&str, Answer)]) {
        let log = SignalLog::open(&self.0.join("data/signals.db")).unwrap();
        let spec = resolve_strategy_spec("sma-cross", Qty::new(Decimal::ONE)).unwrap();
        let (settings, settings_hash) = spec.signal_settings();
        for (day, answer) in days {
            let day = day.parse().unwrap();
            log.add(&LogEntry {
                made_at_ns: 1_772_712_000_000_000_000,
                day,
                since: Some(day),
                instrument: "AAPL".parse().unwrap(),
                currency: "USD".parse().unwrap(),
                answer: answer.clone(),
                close: Decimal::new(20_050, 2),
                official_close: true,
                source: "yahoo".into(),
                strategy: "sma-cross".into(),
                settings: settings.clone(),
                settings_hash: settings_hash.clone(),
                version: "0.9.0".into(),
            })
            .unwrap();
        }
    }
}

#[test]
fn saved_signals_are_shown_in_every_format() {
    let folder = Folder::new("formats");
    folder.save(&[("2026-03-04", Answer::Enter), ("2026-03-05", Answer::Hold)]);
    let text = folder.ok(&["signal", "list"]);
    assert!(
        text.contains("4 Mar 2026  AAPL   ENTER   200.5 USD"),
        "{text}"
    );
    assert!(text.contains("Not shown: 1 check"), "{text}");
    let json = folder.ok(&[
        "--json",
        "signal",
        "list",
        "--all",
        "--strategy",
        "sma-cross",
    ]);
    let json: Value = serde_json::from_str(&json).unwrap();
    let words = |n: usize| json["signals"][n]["signal"].as_str().unwrap();
    assert_eq!((words(0), words(1)), ("hold", "enter"));
    let csv = folder.ok(&["--csv", "signal", "list", "--symbols", "NASDAQ:AAPL"]);
    assert_eq!(csv.lines().count(), 2, "{csv}");
    assert!(csv.contains("\n2026-03-04,AUTO:AAPL,enter,"), "{csv}");
}

#[test]
fn a_look_changes_no_file_and_makes_none() {
    let folder = Folder::new("look");
    let text = folder.ok(&["signal", "list"]);
    assert!(text.contains("No signals are saved yet"), "{text}");
    let files = || std::fs::read_dir(folder.0.join("data")).unwrap().count();
    assert_eq!(files(), 0);

    folder.save(&[("2026-03-04", Answer::Enter)]);
    let read = || std::fs::read(folder.0.join("data/signals.db")).unwrap();
    let before = read();
    folder.ok(&["signal", "list", "--all"]);
    assert_eq!(read(), before);
    // The paper account is another file, which signals never open.
    assert_eq!(files(), 1);
}

#[test]
fn no_command_changes_or_deletes_a_signal() {
    let folder = Folder::new("commands");
    let help = folder.ok(&["signal", "--help"]);
    let commands = help.lines().skip_while(|line| *line != "Commands:").skip(1);
    let commands = commands.take_while(|line| !line.is_empty());
    let names: Vec<&str> = commands
        .filter(|line| line.starts_with("  ") && !line.starts_with("   "))
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    assert_eq!(names, ["check", "list", "score", "help"]);
}

/// A target on this computer: its address, and the bodies of what arrives.
fn target() -> (String, std::sync::mpsc::Receiver<Value>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/hook", listener.local_addr().unwrap());
    let (send, seen) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for socket in listener.incoming() {
            let mut socket = BufReader::new(socket.unwrap());
            let (mut line, mut length) = (String::new(), 0);
            while socket.read_line(&mut line).unwrap() > 2 {
                if let Some(n) = line.to_lowercase().strip_prefix("content-length: ") {
                    length = n.trim().parse().unwrap();
                }
                line.clear();
            }
            let mut body = vec![0; length];
            socket.read_exact(&mut body).unwrap();
            send.send(serde_json::from_slice(&body).unwrap()).unwrap();
            let answer = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
            socket.get_mut().write_all(answer).unwrap();
        }
    });
    (url, seen)
}

/// Without a connection there is no answer, which is told like a change: once, and never as a signal.
#[test]
fn a_message_goes_out_only_with_the_option() {
    let folder = Folder::new("tell");
    let (url, seen) = target();
    std::fs::write(folder.0.join("stockwise.toml"), "notify = [\"webhook\"]\n").unwrap();
    let check = |more: &[&str]| {
        let args = ["signal", "check", "sma-cross", "--symbols", "AAPL"];
        let mut command = folder.command(&[&args[..], more].concat());
        let command = offline(&mut command).env("STOCKWISE_ALERT_WEBHOOK", &url);
        let out = command.output().unwrap();
        // No share has an answer.
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        String::from_utf8(out.stderr).unwrap()
    };
    check(&[]);
    assert!(seen.try_recv().is_err());

    let said = check(&["--tell-changes"]);
    assert!(
        said.contains("note: the changes were sent to webhook"),
        "{said}"
    );
    let message = seen.try_recv().unwrap();
    assert_eq!(message["event"], "signals_changed");
    let text = message["message"].as_str().unwrap();
    assert!(
        text.contains("NO ANSWER for AAPL: prices could not be loaded"),
        "{text}"
    );
    assert!(!text.contains("ENTER") && !text.contains("EXIT"), "{text}");

    let said = check(&["--tell-changes"]);
    assert!(said.contains("note: nothing new to tell webhook"), "{said}");
    assert!(seen.try_recv().is_err());
}

#[test]
fn telling_changes_needs_a_target() {
    let folder = Folder::new("no-target");
    let args = [
        "signal",
        "check",
        "sma-cross",
        "--symbols",
        "AAPL",
        "--tell-changes",
    ];
    let mut command = folder.command(&args);
    let out = offline(&mut command).output().unwrap();
    let said = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(said.contains("`--tell-changes` needs a target"), "{said}");
    assert_eq!(std::fs::read_dir(folder.0.join("data")).unwrap().count(), 0);
}

#[test]
fn a_damaged_log_is_an_error_that_names_it() {
    let folder = Folder::new("damaged");
    std::fs::write(folder.0.join("data/signals.db"), "x".repeat(5000)).unwrap();
    let out = folder.run(&["signal", "list"]);
    let said = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(said.contains("failed to read the signal log at ") && said.contains("signals.db"));
}
