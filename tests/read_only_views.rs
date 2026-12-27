//! Commands that only look at the paper account, and messages to this computer. Offline.
#![cfg(unix)]

mod offline;

use offline::offline;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Home(PathBuf);

impl Home {
    fn new(tag: &str) -> Self {
        let name = format!("stockwise-views-{tag}-{}", std::process::id());
        let home = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        Self(home)
    }

    fn run(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
        offline(&mut command)
            .args(args)
            .current_dir(&self.0)
            .env("HOME", &self.0)
            .env_remove("STOCKWISE_DATA_DIR")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .envs(env.iter().copied())
            .output()
            .unwrap()
    }

    fn account(&self) -> PathBuf {
        let data = if cfg!(target_os = "macos") {
            "Library/Application Support"
        } else {
            ".local/share"
        };
        self.0.join(data).join("stockwise/paper.db")
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const VIEWS: [&[&str]; 3] = [
    &["watch", "--portfolio", "--paper"],
    &["statusbar", "--portfolio", "--paper"],
    &["order", "trades"],
];

/// The accounts and copies of accounts in `folder`.
fn accounts(folder: &Path) -> Vec<String> {
    let files = std::fs::read_dir(folder).into_iter().flatten().flatten();
    let names = files.map(|f| f.file_name().to_string_lossy().into_owned());
    names.filter(|name| name.starts_with("paper")).collect()
}

#[test]
fn a_view_of_the_paper_account_does_not_create_one() {
    for view in VIEWS {
        let home = Home::new(view[0]);
        let out = home.run(view, &[]);
        assert!(out.status.success(), "{out:?}");
        let folder = home.account().parent().unwrap().to_path_buf();
        assert!(accounts(&folder).is_empty(), "{view:?}");
    }
    let home = Home::new("text");
    let out = home.run(VIEWS[0], &[]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("holds no positions"), "{text}");
    assert!(text.contains("100000.00 USD"), "{text}");
}

#[test]
fn a_view_of_an_older_paper_account_does_not_change_its_format() {
    let sql = include_str!("../crates/stockwise-engine/tests/fixtures/paper_format_5.sql");
    for view in VIEWS {
        let home = Home::new(&format!("older-{}", view[0]));
        let account = home.account();
        std::fs::create_dir_all(account.parent().unwrap()).unwrap();
        let db = rusqlite::Connection::open(&account).unwrap();
        db.execute_batch(sql).unwrap();
        drop(db);
        let before = std::fs::read(&account).unwrap();
        // Without prices it may fail, but only after it has read the account.
        let out = home.run(view, &[]);
        assert!(before == std::fs::read(&account).unwrap(), "{out:?}");
        assert_eq!(accounts(account.parent().unwrap()), ["paper.db"]);
    }
}

#[test]
fn a_webhook_on_this_computer_does_not_go_through_a_proxy() {
    let home = Home::new("webhook");
    let listen = || {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        (listener, url)
    };
    let ((webhook, webhook_url), (proxy, proxy_url)) = (listen(), listen());
    for listener in [&webhook, &proxy] {
        listener.set_nonblocking(true).unwrap();
    }
    let answer = std::thread::spawn(move || {
        // The command gives up long before this.
        for _ in 0..3_000 {
            if let Ok((mut socket, _)) = webhook.accept() {
                socket.set_nonblocking(false).unwrap();
                let mut request = [0; 4_096];
                let _ = socket.read(&mut request);
                let reply = "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                socket.write_all(reply.as_bytes()).unwrap();
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        false
    });
    let secret = format!("{webhook_url}/sekrit");
    let env = [
        ("STOCKWISE_ALERT_WEBHOOK", secret.as_str()),
        ("http_proxy", &proxy_url),
        ("HTTP_PROXY", &proxy_url),
    ];
    let out = home.run(&["alert", "test", "webhook"], &env);
    assert!(proxy.accept().is_err(), "the proxy was sent the message");
    assert!(out.status.success(), "{out:?}");
    assert!(answer.join().unwrap());
}
