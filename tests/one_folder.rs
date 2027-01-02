//! `STOCKWISE_DATA_DIR` and `--data-dir`: everything StockWise saves goes into one folder.

use std::path::Path;

/// Every Rust file of the workspace that is not in `target`.
fn sources() -> Vec<(String, String)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut open = vec![root.join("src"), root.join("tests"), root.join("crates")];
    let mut found = Vec::new();
    while let Some(folder) = open.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                open.push(path);
            } else if path.extension().is_some_and(|e| e == "rs" || e == "toml") {
                let name = path.strip_prefix(root).unwrap().to_string_lossy();
                let text = std::fs::read_to_string(&path).unwrap();
                found.push((name.replace('\\', "/"), text));
            }
        }
    }
    assert!(found.len() > 100);
    found
}

/// A folder chosen anywhere else would not follow the setting, and a test of a strategy would touch
/// the real data. Use `stockwise_types::folders` instead, or `account::shared`.
#[test]
fn no_other_code_chooses_a_folder() {
    const FOLDERS: &str = "crates/stockwise-types/src/folders.rs";
    // It writes the settings of AI apps, which are where those apps look.
    const APPS: &str = "crates/stockwise-mcp/src/connect.rs";
    let finders = [
        concat!("dirs", "::"),
        concat!("home_", "dir("),
        concat!("var(\"", "HOME"),
        concat!("var_os(\"", "HOME"),
        concat!("var(\"", "XDG_"),
        concat!("var_os(\"", "XDG_"),
        concat!("env_dir(\"", "XDG_"),
        concat!("env_dir(\"", "APPDATA"),
        concat!("var(\"", "LOCALAPPDATA"),
        concat!("\ndir", "s ="),
        concat!("\ndirector", "ies ="),
    ];
    // How the program itself could find such a folder by name. Tests set these for a program they start.
    let names = [
        "\"HOME\"",
        "\"USERPROFILE\"",
        "APPDATA\"",
        "\"XDG_",
        "Application Support",
        ".local/share",
        "\".config\"",
        "\".cache\"",
    ];
    let mut wrong = Vec::new();
    // The program itself. The other line in that file is the version for the workspace.
    let root = include_str!("../Cargo.toml");
    if root.matches("\ndirs =").count() > 1 {
        wrong.push("Cargo.toml: dirs".to_string());
    }
    for (name, text) in sources() {
        if name == FOLDERS || name == "crates/stockwise-types/Cargo.toml" {
            continue;
        }
        for finder in finders {
            let allowed = name == APPS && finder.starts_with("env_dir");
            if text.contains(finder) && !allowed {
                wrong.push(format!("{name}: {}", finder.trim()));
            }
        }
        let program = name.ends_with(".rs") && (name.starts_with("src/") || name.contains("/src/"));
        if program && name != APPS {
            for line in text.lines().filter(|l| !l.trim_start().starts_with("//")) {
                if names.iter().any(|n| line.contains(n)) {
                    wrong.push(format!("{name}: {}", line.trim()));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "use stockwise_types::folders: {wrong:#?}");
}

/// Somebody who has the setting in their shell must not see tests write there.
/// What stands beside the paper account in use belongs to that account alone. A file that all accounts share, such as
/// the saved signals, goes by `account::shared`, or `--account` would hide it.
#[test]
fn a_shared_file_is_not_looked_for_beside_the_account_in_use() {
    let wrong: Vec<String> = sources()
        .into_iter()
        .filter(|(_, text)| text.contains(concat!("db_path()", ".with_file_name(")))
        .map(|(path, _)| path)
        .collect();
    assert!(
        wrong.is_empty(),
        "use account::shared, or a type that takes the account: {wrong:#?}"
    );
}

#[test]
fn tests_that_start_the_program_take_the_setting_away() {
    for (name, text) in sources() {
        if text.contains("CARGO_BIN_EXE_stockwise") {
            let starts = text.matches(".env(\"HOME\"").count();
            assert!(
                text.matches("STOCKWISE_DATA_DIR").count() >= starts,
                "{name}"
            );
        }
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use serde_json::Value;
    use std::collections::BTreeSet;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::process::{Command, Output};

    struct Place(PathBuf);

    impl Place {
        fn new(tag: &str) -> Self {
            let name = format!("stockwise-one-folder-{tag}-{}", std::process::id());
            let root = std::env::temp_dir().join(name);
            let _ = std::fs::remove_dir_all(&root);
            for folder in ["home", "work"] {
                std::fs::create_dir_all(root.join(folder)).unwrap();
            }
            Self(root)
        }

        fn data(&self) -> PathBuf {
            self.0.join("test-1")
        }

        /// The program with a home folder of its own and no setting.
        fn plain(&self, args: &[&str]) -> Command {
            let mut command = Command::new("sh");
            command
                .args(["-c", "umask 000; exec \"$0\" \"$@\""])
                .arg(env!("CARGO_BIN_EXE_stockwise"))
                .args(args)
                .current_dir(self.0.join("work"))
                .env("HOME", self.0.join("home"))
                // Nothing may be downloaded.
                .env("HTTPS_PROXY", "http://127.0.0.1:1");
            for name in [
                "STOCKWISE_DATA_DIR",
                "STOCKWISE_HOME",
                "XDG_DATA_HOME",
                "XDG_CONFIG_HOME",
                "XDG_CACHE_HOME",
                "CODEX_HOME",
            ] {
                command.env_remove(name);
            }
            command
        }

        fn run(&self, args: &[&str]) -> Output {
            let mut command = self.plain(args);
            command.env("STOCKWISE_DATA_DIR", self.data());
            command.output().unwrap()
        }

        fn ok(&self, args: &[&str]) -> String {
            let out = self.run(args);
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap()
        }

        fn home_files(&self) -> Vec<PathBuf> {
            files(&self.0.join("home"))
        }
    }

    impl Drop for Place {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn files(folder: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut open = vec![folder.to_path_buf()];
        while let Some(folder) = open.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    open.push(path.clone());
                }
                found.push(path);
            }
        }
        found
    }

    /// 120 days up and down, so that averages cross.
    fn prices() -> String {
        let mut text = String::from("Date,Open,High,Low,Close,Volume\n");
        for day in 0..120_i64 {
            let date = chrono::DateTime::from_timestamp((19_358 + day) * 86_400, 0).unwrap();
            let c = 100 + (day % 60 - 30).abs();
            let (date, high, low) = (date.format("%Y-%m-%d"), c + 1, c - 1);
            text.push_str(&format!("{date},{c},{high},{low},{c},5000\n"));
        }
        text
    }

    #[test]
    fn everything_is_saved_in_the_folder_and_only_the_user_can_read_it() {
        let place = Place::new("all");
        std::fs::write(place.0.join("work/mine.csv"), prices()).unwrap();
        let said = place.run(&["order", "status"]);
        assert!(said.status.success(), "{said:?}");
        let first = String::from_utf8(said.stderr).unwrap();
        assert!(first.contains("new folder"), "{first}");
        assert!(first.contains(place.data().to_str().unwrap()), "{first}");
        let next = place.run(&["order", "status"]);
        assert_eq!(String::from_utf8(next.stderr).unwrap(), "");

        let import = [
            "vault",
            "import",
            "AAPL",
            "mine.csv",
            "--split-adjusted",
            "yes",
        ];
        place.ok(&import);
        let test = ["backtest", "sma-cross", "--own-prices", "--symbols", "AAPL"];
        place.ok(&test);
        place.ok(&["report", "--month", "2026-11", "--no-open"]);
        // The last price of AAPL, saved long ago under the name for a line with only that symbol. Offline
        // it is shown again, and saved with the time of this attempt.
        let hash = b"AUTO:AAPL"
            .iter()
            .fold(0xcbf2_9ce4_8422_2325_u64, |hash, b| {
                (hash ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
            });
        let cache = place.data().join("cache");
        std::fs::create_dir(&cache).unwrap();
        std::fs::set_permissions(&cache, PermissionsExt::from_mode(0o700)).unwrap();
        let cache = cache.join(format!("statusbar-{hash:016x}.json"));
        let row = r#"{"id": "AUTO:AAPL", "symbol": "AAPL", "venue": "yahoo", "last": "123.45",
            "bid": null, "ask": null, "size": null, "ts_ns": 1, "prev": null, "fetched_at": 1, "stale": false}"#;
        std::fs::write(
            &cache,
            format!("{{\"attempted_at\": 1, \"rows\": [{row}]}}"),
        )
        .unwrap();
        let line = place.ok(&["-w", "AAPL", "statusbar"]);
        assert!(line.contains("123.45"), "{line}");
        let saved: Value = serde_json::from_slice(&std::fs::read(&cache).unwrap()).unwrap();
        assert!(saved["attempted_at"].as_i64().unwrap() > 1, "{saved}");

        let names: BTreeSet<String> = std::fs::read_dir(place.data())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        for name in [
            "paper.db",
            "vault",
            "last-backtest.json",
            "reports",
            "cache",
        ] {
            assert!(names.contains(name), "{name}: {names:?}");
        }
        assert_eq!(place.home_files(), [] as [PathBuf; 0]);
        let mut all = files(&place.data());
        all.push(place.data());
        for path in all {
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "{}: {mode:o}", path.display());
        }
    }

    /// They are kept with the settings, which are in another usual folder than the account.
    #[test]
    fn imported_holdings_and_trades_are_those_of_the_folder() {
        let place = Place::new("holdings");
        let work = place.0.join("work");
        std::fs::write(
            work.join("shares.csv"),
            "Holdings statement for stocks as on 20-10-2026,,,\n\
             Stock Name,ISIN,Quantity,Average buy price\n\
             ASIAN PAINTS LIMITED,INE021A01026,100,2410.04\n",
        )
        .unwrap();
        std::fs::write(
            work.join("orders.csv"),
            "Order history for stocks from 01-01-2026 to 31-03-2026,,,,,,,,,\n\
             Stock name,Symbol,ISIN,Type,Quantity,Value,Exchange,Exchange Order Id,Execution date and time,Order status\n\
             ASIAN PAINTS LIMITED,ASIANPAINT,INE021A01026,BUY,10,24100.5,NSE,1100000000000001,16-03-2026 10:15 AM,Executed\n",
        )
        .unwrap();
        let import = ["holdings", "import", "shares.csv", "--broker", "groww"];
        let known = ["--match", "INE021A01026=ASIANPAINT.NS", "--yes"];
        place.ok(&[&import[..], &known].concat());
        place.ok(&[
            "holdings",
            "trades",
            "orders.csv",
            "--broker",
            "groww",
            "--yes",
        ]);
        assert_eq!(place.home_files(), [] as [PathBuf; 0]);
        let holdings = place.data().join("holdings");
        for name in ["groww.json", "groww-trades.json"] {
            assert!(holdings.join(name).exists(), "{name}");
        }
        for path in files(&place.data()) {
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "{}: {mode:o}", path.display());
        }
        // They are read from there too: another folder has none.
        let returns = ["--json", "holdings", "returns"];
        let other = place.0.join("test-2");
        let mut command = place.plain(&returns);
        let out = command.env("STOCKWISE_DATA_DIR", other).output().unwrap();
        let said = String::from_utf8(out.stderr).unwrap();
        assert!(said.contains("no trades are saved"), "{said}");
        let said = String::from_utf8(place.run(&returns).stderr).unwrap();
        assert!(!said.contains("no trades are saved"), "{said}");
    }

    #[test]
    fn the_settings_and_the_paper_account_are_those_of_the_folder() {
        let place = Place::new("settings");
        std::fs::create_dir_all(place.data()).unwrap();
        std::fs::write(place.data().join("config.toml"), "nonsense = 1").unwrap();
        let out = place.run(&["order", "status"]);
        assert!(!out.status.success());
        let said = String::from_utf8(out.stderr).unwrap();
        assert!(said.contains("failed to load config"), "{said}");
        // Without the setting that file does not count.
        let out = place.plain(&["order", "status"]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(!place.data().join("paper.db").exists());
        assert!(!place.home_files().is_empty());
    }

    #[test]
    fn the_option_comes_before_the_environment() {
        let place = Place::new("option");
        let other = place.0.join("test-2");
        place.ok(&["--data-dir", other.to_str().unwrap(), "order", "status"]);
        place.ok(&["order", "status", "--data-dir", other.to_str().unwrap()]);
        assert!(other.join("paper.db").exists());
        assert!(!place.data().exists());
    }

    #[test]
    fn a_folder_that_cannot_be_used_is_an_error_and_nothing_goes_to_the_usual_one() {
        let place = Place::new("refused");
        let closed = place.0.join("closed");
        std::fs::create_dir_all(&closed).unwrap();
        std::fs::write(place.0.join("file"), "").unwrap();
        std::fs::set_permissions(&closed, PermissionsExt::from_mode(0o500)).unwrap();
        let superuser = std::fs::write(closed.join("probe"), "").is_ok();
        let mut cases = vec![
            (PathBuf::new(), "invalid_input"),
            (PathBuf::from("relative"), "invalid_input"),
            (PathBuf::from("~/test"), "invalid_input"),
            (place.0.join("file"), "io"),
        ];
        if !superuser {
            cases.extend([(closed.clone(), "io"), (closed.join("new"), "io")]);
        }
        for (folder, code) in cases {
            for args in [
                &["--json", "order", "status"][..],
                &["--json", "vault", "ls"],
                &["--json", "statusbar", "-w", "AAPL"],
                &["--json", "folder"],
                &["--json", "mcp"],
            ] {
                let mut command = place.plain(args);
                let out = command.env("STOCKWISE_DATA_DIR", &folder).output().unwrap();
                assert_eq!(out.status.code(), Some(1), "{folder:?} {args:?}: {out:?}");
                let said: Value = serde_json::from_slice(&out.stderr).unwrap();
                assert_eq!(said["error"]["code"], code, "{said}");
                let text = said["error"]["message"].as_str().unwrap();
                assert!(text.contains("STOCKWISE_DATA_DIR"), "{text}");
            }
        }
        std::fs::set_permissions(&closed, PermissionsExt::from_mode(0o700)).unwrap();
        assert_eq!(place.home_files(), [] as [PathBuf; 0]);
        assert_eq!(files(&place.0.join("work")), [] as [PathBuf; 0]);
    }

    #[test]
    fn folder_says_where_everything_is() {
        let place = Place::new("says");
        let data = place.data();
        let said: Value = serde_json::from_str(&place.ok(&["--json", "folder"])).unwrap();
        assert_eq!(said["folder"], data.to_str().unwrap());
        assert_eq!(said["set_by"], "STOCKWISE_DATA_DIR");
        for (key, name) in [
            ("paper_account", "paper.db"),
            ("saved_prices", "vault"),
            ("signal_log", "signals.db"),
            ("screens", "screens.db"),
            ("company_figures", "figures.json"),
            ("watchlists", "watchlists.json"),
            ("alert_notes", "alerts.db"),
            ("holdings", "holdings"),
            ("cache", "cache"),
        ] {
            assert_eq!(said[key], data.join(name).to_str().unwrap(), "{key}");
        }
        assert_eq!(said["settings"], Value::Null);
        std::fs::write(data.join("config.toml"), "").unwrap();
        let said: Value = serde_json::from_str(&place.ok(&["--json", "folder"])).unwrap();
        assert_eq!(said["settings"], data.join("config.toml").to_str().unwrap());
        let text = place.ok(&["folder"]);
        assert!(text.contains(data.to_str().unwrap()), "{text}");
        assert!(text.contains("STOCKWISE_DATA_DIR"), "{text}");

        let out = place.plain(&["--json", "folder"]).output().unwrap();
        let said: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(said["set_by"], Value::Null);
        let account = said["paper_account"].as_str().unwrap();
        assert!(account.starts_with(place.0.join("home").to_str().unwrap()));
        assert_eq!(place.home_files(), [] as [PathBuf; 0]);
    }

    #[test]
    fn the_setting_of_0_8_2_is_named_once_and_its_folder_is_not_opened() {
        let place = Place::new("old");
        let old = place.0.join("old");
        let mut command = place.plain(&["order", "status"]);
        let out = command.env("STOCKWISE_HOME", &old).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let said = String::from_utf8(out.stderr).unwrap();
        assert_eq!(said.matches("STOCKWISE_HOME").count(), 1, "{said}");
        assert!(said.contains("STOCKWISE_DATA_DIR"), "{said}");
        assert!(!old.exists());
        // With the new setting there is nothing to warn about.
        place.ok(&["folder"]);
        let mut command = place.plain(&["order", "status"]);
        command.env("STOCKWISE_HOME", &old);
        let out = command.env("STOCKWISE_DATA_DIR", place.data()).output();
        assert_eq!(String::from_utf8(out.unwrap().stderr).unwrap(), "");
    }

    #[test]
    fn connecting_claude_code_again_changes_the_folder() {
        let place = Place::new("claude");
        // A stand-in for the real one.
        let bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-bin");
        let entry = place.0.join("entry");
        let connect = |command: &mut Command| {
            let path = format!("{}:/usr/bin:/bin", bin.display());
            let out = command.env("PATH", path).env("ENTRY", &entry).output();
            let out = out.unwrap();
            assert!(out.status.success(), "{out:?}");
            serde_json::from_slice::<Value>(&out.stdout).unwrap();
            std::fs::read_to_string(&entry).unwrap()
        };
        let args = ["--json", "connect", "claude-code"];
        assert!(!connect(&mut place.plain(&args)).contains("--data-dir"));
        let mut with_folder = place.plain(&args);
        with_folder.env("STOCKWISE_DATA_DIR", place.data());
        let said = connect(&mut with_folder);
        let wanted = format!("--data-dir {}", place.data().display());
        assert!(said.contains(&wanted), "{said}");
        assert!(!connect(&mut place.plain(&args)).contains("--data-dir"));
    }

    /// Claude Code keeps its own settings, so they are read to know what the entry was before.
    #[test]
    fn connecting_claude_code_again_says_that_it_can_do_more() {
        let place = Place::new("claude-reads");
        let bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-bin");
        let connect = |options: &[&str]| {
            let args = [&["connect", "claude-code"], options].concat();
            let mut command = place.plain(&args);
            command.env_remove("CLAUDE_CONFIG_DIR");
            command.env("PATH", format!("{}:/usr/bin:/bin", bin.display()));
            let out = command.env("ENTRY", place.0.join("entry")).output();
            let out = out.unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout)
                .unwrap()
                .contains("Until now this app could only read")
        };
        assert!(!connect(&[]));
        let settings =
            r#"{"mcpServers":{"stockwise":{"command":"stockwise","args":["mcp","--read-only"]}}}"#;
        std::fs::write(place.0.join("home/.claude.json"), settings).unwrap();
        assert!(!connect(&["--read-only"]));
        assert!(connect(&[]));
    }

    /// An AI app starts the server with an environment of its own, so the entry names the folder.
    #[test]
    fn connect_passes_the_folder_on_and_the_server_uses_it() {
        let place = Place::new("connect");
        let data = place.data();
        place.ok(&["connect", "cursor"]);
        let entry = std::fs::read_to_string(place.0.join("home/.cursor/mcp.json")).unwrap();
        let entry: Value = serde_json::from_str(&entry).unwrap();
        let args = &entry["mcpServers"]["stockwise"]["args"];
        let args: Vec<&str> = serde_json::from_value::<Vec<String>>(args.clone())
            .unwrap()
            .leak()
            .iter()
            .map(String::as_str)
            .collect();
        assert_eq!(args, ["mcp", "--data-dir", data.to_str().unwrap()]);

        // As the app does it: without the variable, and with one request.
        let input = place.0.join("requests");
        let request = |id: u32, method: &str, params: &str| {
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"{method}\",\"params\":{params}}}\n"
            )
        };
        let hello = r#"{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}"#;
        let ready = "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n";
        let positions = r#"{"name":"get_paper_positions","arguments":{}}"#;
        std::fs::write(
            &input,
            request(1, "initialize", hello) + ready + &request(2, "tools/call", positions),
        )
        .unwrap();
        let mut server = place.plain(&args);
        let mut server = server
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = server.stdin.take().unwrap();
        std::io::Write::write_all(&mut stdin, &std::fs::read(&input).unwrap()).unwrap();
        let mut answers = std::io::BufReader::new(server.stdout.take().unwrap());
        for _ in 0..2 {
            let mut line = String::new();
            std::io::BufRead::read_line(&mut answers, &mut line).unwrap();
            assert!(!line.is_empty(), "the server stopped");
        }
        drop(stdin);
        let _ = server.kill();
        let _ = server.wait();
        assert!(data.join("paper.db").exists());
        let outside: Vec<_> = place.home_files();
        assert!(
            outside
                .iter()
                .all(|p| p.starts_with(place.0.join("home/.cursor"))),
            "{outside:?}"
        );
    }
}
