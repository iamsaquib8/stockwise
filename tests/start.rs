//! The program starts with the little stack that some systems give it, and ends as it should. All offline.

use std::process::{Command, Output};

/// Commands that end at once. The last one parses many options and is refused.
const COMMANDS: [(&[&str], i32); 5] = [
    (&["--version"], 0),
    (&["--help"], 0),
    (&["run", "--help"], 0),
    (
        &[
            "backtest",
            "no-such-rule",
            "--symbols",
            "AAPL,MSFT",
            "--from",
            "2024-01-01",
            "--to",
            "2024-02-01",
            "--resolution",
            "1d",
            "--size",
            "25%",
            "--fill",
            "close",
            "--slippage",
            "fixed",
            "--dividends",
            "off",
            "--walkforward",
            "--cpcv",
            "--monte-carlo",
            "10",
            "--json",
        ],
        1,
    ),
    (&["order", "buy"], 2),
];

fn text(out: &Output) -> String {
    let both = [out.stdout.as_slice(), &out.stderr].concat();
    String::from_utf8_lossy(&both).into_owned()
}

/// Runs on every system. Windows gives the main thread 1 MB.
#[test]
fn it_starts_and_gives_its_exit_code() {
    let data = std::env::temp_dir().join(format!("stockwise-start-{}", std::process::id()));
    for (args, code) in COMMANDS {
        let out = Command::new(env!("CARGO_BIN_EXE_stockwise"))
            .args(args)
            .env("STOCKWISE_DATA_DIR", &data)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code), "{args:?}: {}", text(&out));
    }
    let _ = std::fs::remove_dir_all(&data);
}

/// `script` in a shell, with the program as `"$0"`, its arguments, and few variables: they count as stack.
#[cfg(unix)]
fn in_shell(script: &str, args: &[&str], data: &std::path::Path) -> Output {
    Command::new("/bin/sh")
        .args(["-c", script, env!("CARGO_BIN_EXE_stockwise")])
        .args(args)
        .env_clear()
        .env("HOME", data)
        .env("STOCKWISE_DATA_DIR", data)
        .output()
        .unwrap()
}

/// The main thread only starts the one that does the work. Without that, the program needs 160 KB in this build
/// and about 1 MB in one without optimisation, which is all that Windows gives.
#[cfg(unix)]
#[test]
fn it_needs_no_more_than_a_small_main_stack() {
    let data = std::env::temp_dir().join(format!("stockwise-stack-{}", std::process::id()));
    std::fs::create_dir_all(&data).unwrap();
    for (args, code) in COMMANDS {
        let out = in_shell("ulimit -s 128 && exec \"$0\" \"$@\"", args, &data);
        assert_eq!(out.status.code(), Some(code), "{args:?}: {}", text(&out));
    }
    std::fs::remove_dir_all(&data).unwrap();
}

/// Its output cannot be written: the file may not grow. Rust ends such a panic with 101.
#[cfg(unix)]
#[test]
fn a_panic_is_told_and_gives_101() {
    let data = std::env::temp_dir().join(format!("stockwise-panic-{}", std::process::id()));
    std::fs::create_dir_all(&data).unwrap();
    let script = "trap '' XFSZ; ulimit -f 0; exec \"$0\" \"$@\" > \"$HOME/out.txt\"";
    let out = in_shell(script, &["venue", "ls"], &data);
    assert_eq!(out.status.code(), Some(101), "{}", text(&out));
    assert!(text(&out).contains("thread 'main'"), "{}", text(&out));
    std::fs::remove_dir_all(&data).unwrap();
}
