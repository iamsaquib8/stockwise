//! `stockwise feedback --print` end to end: it prints the issue-form link
//! (and never starts a browser), with only the template and the version in
//! the query, and it runs on an invalid config file.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

struct TestHome(PathBuf);

impl TestHome {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "stockwise-feedback-command-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn config(&self) -> PathBuf {
        self.0.join("config.toml")
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_stockwise"))
            .args(args)
            .env("STOCKWISE_HOME", &self.0)
            .env("STOCKWISE_CONFIG", self.config())
            .env("STOCKWISE_KEYRING", "off")
            .env_remove("STOCKWISE_MARKET")
            .env_remove("STOCKWISE_PORTFOLIO")
            .output()
            .unwrap()
    }
}

impl Drop for TestHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The one line `--print` writes to stdout.
fn printed_url(out: &Output) -> String {
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout.clone()).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "expected only the URL, got {stdout:?}");
    lines[0].to_string()
}

/// The query's keys, in order.
fn query_keys(url: &str) -> Vec<String> {
    let (_, q) = url.split_once('?').expect("a query string");
    q.split('&')
        .map(|kv| kv.split_once('=').expect("key=value").0.to_string())
        .collect()
}

#[test]
fn print_writes_the_bug_report_link_with_only_template_and_version() {
    let home = TestHome::new();
    let url = printed_url(&home.run(&["feedback", "--print"]));
    let prefix = format!(
        "https://github.com/iamsaquib8/stockwise/issues/new?template=bug_report.yml&version={}%20%28",
        env!("CARGO_PKG_VERSION")
    );
    assert!(url.starts_with(&prefix), "{url}");
    assert!(url.ends_with("%29"), "{url}");
    assert_eq!(query_keys(&url), ["template", "version"]);
    assert!(
        !url.contains(' ') && !url.contains('('),
        "not encoded: {url}"
    );
    // Same link with the kind spelled out.
    assert_eq!(printed_url(&home.run(&["feedback", "bug", "--print"])), url);
}

#[test]
fn print_idea_writes_the_feature_request_link() {
    let home = TestHome::new();
    let url = printed_url(&home.run(&["feedback", "idea", "--print"]));
    assert_eq!(
        url,
        "https://github.com/iamsaquib8/stockwise/issues/new?template=feature_request.yml"
    );
}

#[test]
fn print_runs_with_an_invalid_config_file_and_leaks_none_of_it() {
    let home = TestHome::new();
    fs::write(
        home.config(),
        "market = \"in\"\nportfolio = \"secret-book\"\nbogus = 1\n",
    )
    .unwrap();
    // The file is invalid: an offline command outside the repair list stops.
    assert!(!home.run(&["man"]).status.success());
    let url = printed_url(&home.run(&["feedback", "--print"]));
    assert_eq!(query_keys(&url), ["template", "version"]);
    assert!(!url.contains("secret"), "{url}");
}

#[test]
fn unknown_kind_is_rejected() {
    let home = TestHome::new();
    let out = home.run(&["feedback", "complaint", "--print"]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
}
