//! What `run --once` says before it needs any price. All offline.
#![cfg(unix)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn home(name: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!("stockwise-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    home
}

fn run(home: &Path, args: &[&str], webhook: Option<&str>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
    command
        .args(args)
        .current_dir(home)
        .env("HOME", home)
        .env_remove("STOCKWISE_DATA_DIR")
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_CONFIG_HOME");
    if let Some(url) = webhook {
        command.env("STOCKWISE_ALERT_WEBHOOK", url);
    }
    command.output().unwrap()
}

#[test]
fn it_refuses_what_has_no_night_between_two_days() {
    let home = home("once-refused");
    for (args, why) in [
        (&["--symbols", "AAPL,BTC-USD"][..], "around the clock"),
        (
            &["--symbols", "AAPL", "--resolution", "1m"],
            "finished days",
        ),
    ] {
        let args = [&["--json", "run", "sma-cross", "--once"], args].concat();
        let out = run(&home, &args, None);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{err}");
        assert!(err.contains("invalid_input") && err.contains(why), "{err}");
    }
    let out = run(&home, &["run", "sma-cross", "--once", "--live"], None);
    assert_eq!(out.status.code(), Some(2));
    std::fs::remove_dir_all(&home).unwrap();
}

/// The commands in the ready files for launchd and systemd get as far as the check of the symbols.
#[test]
fn the_ready_files_start_it() {
    let home = home("once-files");
    let file = |name: &str| {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/run-once");
        std::fs::read_to_string(dir.join(name)).unwrap()
    };
    let plist = file("com.example.stockwise.run-once.plist");
    let list = plist.split("<array>").nth(1).unwrap();
    let list = list.split("</array>").next().unwrap();
    let mac = list.split("<string>").skip(1);
    let mac: Vec<_> = mac.map(|s| s.split("</string>").next().unwrap()).collect();
    let service = file("stockwise-run-once.service");
    let line = service.lines().find_map(|l| l.strip_prefix("ExecStart="));
    let linux: Vec<_> = line.unwrap().split(' ').collect();
    for command in [mac, linux] {
        assert!(command[0].ends_with("/stockwise"), "{command:?}");
        // A coin is refused before anything needs the internet, and only with `--once`.
        let args: Vec<_> = command[1..]
            .iter()
            .map(|arg| if *arg == "AAPL,MSFT" { "BTC-USD" } else { arg })
            .collect();
        assert!(args.contains(&"BTC-USD"), "{args:?}");
        let out = run(&home, &args, None);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("around the clock"), "{args:?}: {err}");
    }
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn a_failure_goes_to_the_targets_of_notify() {
    let home = home("once-alert");
    std::fs::write(home.join("stockwise.toml"), "notify = [\"webhook\"]\n").unwrap();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/hook", server.local_addr().unwrap());
    let heard = std::thread::spawn(move || {
        let (mut stream, _) = server.accept().unwrap();
        let mut text = Vec::new();
        let mut part = [0; 4096];
        // The body is JSON and ends with a brace.
        while !text.ends_with(b"}") {
            let n = stream.read(&mut part).unwrap();
            assert!(n > 0, "{}", String::from_utf8_lossy(&text));
            text.extend_from_slice(&part[..n]);
        }
        let answer = "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
        stream.write_all(answer.as_bytes()).unwrap();
        String::from_utf8(text).unwrap()
    });
    let args = ["run", "sma-cross", "--once", "--symbols", "BTC-USD"];
    let out = run(&home, &args, Some(&url));
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    // Without this the thread would wait for ever.
    assert!(err.contains("around the clock"), "{err}");
    if !heard.is_finished() {
        let _ = std::net::TcpStream::connect(url["http://".len()..].trim_end_matches("/hook"));
    }
    let text = heard.join().unwrap();
    assert!(text.contains("\"event\":\"run_failed\""), "{text}");
    assert!(
        text.contains("sma-cross") && text.contains("around the clock"),
        "{text}"
    );
    std::fs::remove_dir_all(&home).unwrap();
}
