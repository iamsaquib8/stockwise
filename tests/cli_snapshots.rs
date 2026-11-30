//! CLI snapshot tests (trycmd): each `tests/cmd/*.trycmd` file is a list of
//! `$ stockwise ...` commands with their expected output (stdout and stderr
//! together) and exit code (`? 1`; none means success).
//!
//! Every case is offline and isolated:
//! - it runs in a scratch copy of `<case>.in/` (at least an empty
//!   `config.toml`, plus any fixture files), which is the data directory
//!   (`STOCKWISE_HOME=.`) and holds the config file (`STOCKWISE_CONFIG`), so
//!   the commands in one file share state and never see the developer's own;
//! - every proxy variable points at a local listener that drops each
//!   connection and counts it: a command that tries to reach the network
//!   fails fast, and the test fails if anything connected at all;
//! - colour, language, time zone and the developer's `STOCKWISE_*` variables
//!   are fixed or cleared.
//!
//! After an intended output change, update the snapshots and review the diff:
//!
//! ```bash
//! TRYCMD=overwrite cargo test --test cli_snapshots
//! ```
//!
//! In an expected line `[..]` matches any text and `...` on its own line
//! matches any number of lines: use them for today's date, the version and
//! long output a case does not test.

use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Variables from the developer's shell that change the output.
fn is_cleared(name: &str) -> bool {
    name.starts_with("STOCKWISE_")
        || name.ends_with("_API_KEY")
        || [
            "CLICOLOR",
            "CLICOLOR_FORCE",
            "NO_PROXY",
            "no_proxy",
            "OLLAMA_HOST",
            "LC_ALL",
            "LC_MESSAGES",
            "LANG",
        ]
        .contains(&name)
}

/// A case without its own scratch directory would run in the repository
/// with `STOCKWISE_HOME=.`: each `<case>.trycmd` needs `<case>.in/` with a
/// `config.toml` (the template) and `<case>.out/` (which turns the sandbox
/// on; its `.keep` checks no files).
fn assert_cases_are_sandboxed(dir: &Path) -> usize {
    let mut cases = 0;
    for entry in std::fs::read_dir(dir).expect("tests/cmd") {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "trycmd") {
            cases += 1;
            assert!(
                path.with_extension("in").join("config.toml").is_file(),
                "{}: add {}/config.toml (empty)",
                path.display(),
                path.with_extension("in").display()
            );
            assert!(
                path.with_extension("out").is_dir(),
                "{}: add {}/.keep so the case runs in a scratch copy",
                path.display(),
                path.with_extension("out").display()
            );
        }
    }
    cases
}

/// A local "proxy" that closes every connection at once and counts them.
fn counting_proxy() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a local port");
    let url = format!("http://{}", listener.local_addr().unwrap());
    let connections = Arc::new(AtomicUsize::new(0));
    let count = connections.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            count.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    (url, connections)
}

#[test]
fn cli_snapshots() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/cmd");
    assert!(
        assert_cases_are_sandboxed(&dir) > 0,
        "no cases in tests/cmd"
    );

    let cleared: Vec<_> = std::env::vars_os()
        .filter_map(|(k, _)| k.into_string().ok())
        .filter(|k| is_cleared(k))
        .collect();
    for name in cleared {
        // SAFETY: this test binary has a single test and no other thread
        // has started yet, so nothing reads the environment while it
        // changes; the commands under test copy it when they start.
        unsafe { std::env::remove_var(name) };
    }
    // The scratch directories are the data directory, which StockWise makes
    // owner-only (with a note on stderr) when it finds it open to others.
    // Creating them owner-only keeps that Unix-only note out of the output.
    #[cfg(unix)]
    // SAFETY: umask has no preconditions; it only sets this process's mask.
    unsafe {
        libc::umask(0o077);
    }

    let (proxy, connections) = counting_proxy();
    let cases = trycmd::TestCases::new();
    cases
        .register_bin("stockwise", Path::new(env!("CARGO_BIN_EXE_stockwise")))
        .default_bin_name("stockwise")
        .env("STOCKWISE_HOME", ".")
        .env("STOCKWISE_CONFIG", "config.toml")
        .env("STOCKWISE_LANG", "en")
        .env("STOCKWISE_REDIS_URL", "off")
        .env("NO_COLOR", "1")
        .env("CLICOLOR_FORCE", "0")
        .env("TZ", "UTC");
    for var in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        cases.env(var, proxy.as_str());
    }
    cases.case("tests/cmd/*.trycmd");
    cases.run();

    assert_eq!(
        connections.load(Ordering::SeqCst),
        0,
        "a snapshot case tried to reach the network; tests/cmd holds offline commands only"
    );
}
