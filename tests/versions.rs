//! What a script is told about versions and about what will be removed. All offline.

mod offline;

use offline::offline;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Place(PathBuf);

impl Place {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("stockwise-v-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // The first command names a new folder on stderr, so make it now.
        std::fs::create_dir_all(dir.join("data")).unwrap();
        Self(dir)
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
        command
            .args(args)
            .current_dir(&self.0)
            .env("HOME", &self.0)
            .env("STOCKWISE_DATA_DIR", self.0.join("data"))
            .env_remove("STOCKWISE_HOME");
        offline(&mut command).output().unwrap()
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// The error object, the last line on stderr.
fn error(out: &Output) -> (String, String) {
    assert!(!out.status.success(), "{out:?}");
    let stderr = text(&out.stderr);
    let last = stderr.lines().last().unwrap();
    let said: Value = serde_json::from_str(last).unwrap();
    let field = |key: &str| said["error"][key].as_str().unwrap().to_string();
    (field("code"), field("message"))
}

fn write(path: &Path, content: &str) {
    std::fs::write(path, content).unwrap();
}

#[test]
fn a_script_can_name_the_output_version_it_reads() {
    let place = Place::new("output");
    for format in ["--json", "--csv"] {
        let usual = place.run(&[format, "order", "positions"]);
        let named = place.run(&[format, "--output-version", "1", "order", "positions"]);
        assert!(named.status.success(), "{named:?}");
        assert_eq!(usual.stdout, named.stdout);
    }
    for wrong in ["2", "0", "one"] {
        let out = place.run(&["--json", "order", "positions", "--output-version", wrong]);
        assert_eq!(out.status.code(), Some(2));
        let (code, message) = error(&out);
        assert_eq!(code, "usage");
        assert!(message.contains("writes output version 1"), "{message}");
        assert_eq!(message.contains("update stockwise"), wrong == "2");
        assert!(out.stdout.is_empty());
    }
    let alone = place.run(&["--output-version", "1", "order", "positions"]);
    assert_eq!(alone.status.code(), Some(1));
}

#[test]
fn settings_and_strategies_of_a_newer_version_are_refused() {
    let place = Place::new("files");
    let strategy = "name = 'a'\nkind = 'sma_cross'\norder_qty = '1'\n";
    write(
        &place.file("new.toml"),
        &format!("brand_new = 1\nformat_version = 2\n{strategy}"),
    );
    let out = place.run(&["--json", "backtest", "new.toml", "--symbols", "AAPL"]);
    let (code, message) = error(&out);
    assert_eq!(code, "invalid_input");
    assert!(
        message.contains("new.toml has format 2, but this version reads up to 1"),
        "{message}"
    );

    write(&place.file("stockwise.toml"), "format_version = 1\n");
    assert!(place.run(&["order", "positions"]).status.success());
    write(
        &place.file("stockwise.toml"),
        "brand_new = 1\nformat_version = 2\n",
    );
    let (code, message) = error(&place.run(&["--json", "order", "positions"]));
    assert_eq!(code, "invalid_input");
    assert!(message.contains("update stockwise"), "{message}");
}

#[test]
fn saved_data_of_a_newer_version_is_refused_with_the_same_code() {
    let place = Place::new("data");
    let data = place.file("data");
    std::fs::create_dir_all(data.join("vault")).unwrap();
    write(
        &place.file("stockwise.toml"),
        "[[alerts]]\nwhen = \"AAPL > 350\"\n",
    );
    for (file, args) in [
        ("signals.db", &["--json", "signal", "list"][..]),
        ("screens.db", &["--json", "screen", "list"]),
        ("alerts.db", &["--json", "alert", "check"]),
        ("paper.db", &["--json", "order", "positions"]),
        ("vault/catalog.db", &["--json", "vault", "ls"]),
    ] {
        let path = data.join(file);
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE later (x); PRAGMA user_version = 99;")
            .unwrap();
        drop(db);
        let before = std::fs::read(&path).unwrap();
        let (code, message) = error(&place.run(args));
        assert_eq!(code, "invalid_input", "{file}: {message}");
        assert!(message.contains("format 99"), "{file}: {message}");
        assert!(message.contains("update stockwise"), "{file}: {message}");
        assert_eq!(std::fs::read(&path).unwrap(), before, "{file}");
    }

    std::fs::create_dir_all(data.join("holdings")).unwrap();
    std::fs::create_dir_all(data.join("run-history")).unwrap();
    write(
        &data.join("run-history/1-1.jsonl"),
        r#"{"start":{"started_ns":1,"strategy":"sma-cross","name":"sma-cross","file":null,"params":"","size":null,"symbols":["AAPL"],"resolution":"1d","risk":{"max_order_notional":"100000","max_position_weight_pct":"25","max_daily_loss":"5000","kill_switch_armed":false}}}"#,
    );
    for (file, body, args) in [
        (
            "holdings/groww.json",
            r#"{"format":99,"broker":"groww","as_of":null,"holdings":[],"left_out":[]}"#,
            &["--json", "holdings", "risk"][..],
        ),
        (
            "holdings/groww-trades.json",
            r#"{"format":99,"broker":"groww","trades":[]}"#,
            &["--json", "holdings", "returns"],
        ),
        (
            "paused.json",
            r#"{"format":99,"strategies":{}}"#,
            &["--json", "resume", "sma-cross"],
        ),
    ] {
        let path = data.join(file);
        write(&path, body);
        let before = std::fs::read(&path).unwrap();
        let (code, message) = error(&place.run(args));
        assert_eq!(code, "invalid_input", "{file}: {message}");
        assert!(message.contains("update"), "{file}: {message}");
        assert_eq!(std::fs::read(&path).unwrap(), before, "{file}");
    }
}

#[test]
fn a_deprecated_option_warns_on_stderr_and_never_in_the_output() {
    let place = Place::new("old");
    // Ends at once: the strategy does not exist.
    let run =
        |more: &[&str]| place.run(&[&["run", "none.toml", "--symbols", "AAPL"], more].concat());
    assert!(!text(&run(&[]).stderr).contains("deprecated"));
    let out = run(&["--headless"]);
    assert_eq!(text(&out.stderr).matches("warning: ").count(), 1);
    assert!(text(&out.stderr).starts_with("warning: `run --headless` is deprecated"));
    assert!(out.stdout.is_empty());
    let out = run(&["--headless", "--json"]);
    error(&out);
    assert!(!text(&out.stderr).contains("warning"));
}
