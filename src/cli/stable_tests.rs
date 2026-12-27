//! Keeps the commands that `docs/stability.md` calls stable. Take a line or an option out of here only
//! together with that page, and with a `removed` changelog entry.

use super::Cli;
use clap::CommandFactory;
use std::collections::BTreeSet;

/// Each stable command and its options. `=` marks the ones that take a value. A new command or option
/// is added when it is decided that it stays.
const STABLE: &[(&str, &str)] = &[
    ("tui", "--size="),
    ("watch", "--stream --alert= --notify= --portfolio --paper"),
    ("dashboard", "--port= --no-open"),
    ("report", "--month= --no-open"),
    ("statusbar", "--format= --pct-only --portfolio --paper"),
    ("holdings import", "--broker= --match= --yes"),
    ("holdings trades", "--broker= --yes"),
    ("holdings returns", "--to="),
    (
        "vault pull",
        "--file= --source= --market= --resolution= --from= --to=",
    ),
    ("vault record", "--duration-secs="),
    (
        "vault import",
        "--split-adjusted= --currency= --resolution= --replace",
    ),
    ("vault ls", "--own"),
    ("vault verify", "--symbol= --own"),
    ("vault export", "--format= --out="),
    (
        "backtest",
        "--walkforward --cpcv --monte-carlo= --fill= --slippage= --max-volume= --dividends= --size= \
         --symbols= --file= --from= --to= --resolution= --report= --force --source= --own-prices",
    ),
    (
        "signal check",
        "--symbols= --group= --file= --from= --no-log",
    ),
    ("signal list", "--symbols= --strategy= --all"),
    (
        "run",
        "--paper --symbols= --file= --resolution= --size= --once",
    ),
    ("compare", "--symbols= --resolution= --size= --from="),
    ("order buy", "--limit= --dry-run --intraday"),
    ("order sell", "--limit= --dry-run --intraday"),
    ("order cancel", ""),
    ("order status", "--order-id="),
    ("order positions", ""),
    ("order currency", ""),
    ("order check", ""),
    ("alert set", ""),
    ("alert forget", ""),
    ("alert test", ""),
    ("venue ls", ""),
    ("venue login", ""),
    ("venue status", ""),
    ("venue test", ""),
    ("mcp", "--transport= --port= --read-only"),
    ("folder", ""),
    ("connect", "--list --read-only"),
];

/// The options of every command.
const EVERYWHERE: &str = "--watch= --config= --data-dir= --json --csv --output-version=";

fn options(command: &clap::Command) -> BTreeSet<String> {
    let long = |arg: &clap::Arg| {
        let value = if arg.get_action().takes_values() {
            "="
        } else {
            ""
        };
        arg.get_long().map(|name| format!("--{name}{value}"))
    };
    command.get_arguments().filter_map(long).collect()
}

#[test]
fn every_stable_command_and_option_still_exists() {
    let top = Cli::command();
    let missing = |command: &clap::Command, promised: &str| -> Vec<String> {
        let there = options(command);
        let promised = promised.split_whitespace().map(String::from);
        promised.filter(|option| !there.contains(option)).collect()
    };
    assert_eq!(missing(&top, EVERYWHERE), [] as [String; 0]);
    for (name, promised) in STABLE {
        let mut command = &top;
        for word in name.split(' ') {
            let next = command.find_subcommand(word);
            command = next.unwrap_or_else(|| panic!("`stockwise {name}` is gone"));
        }
        assert_eq!(missing(command, promised), [] as [String; 0], "{name}");
    }
}

#[test]
fn the_page_lists_the_same_stable_commands() {
    let page = concat!(env!("CARGO_MANIFEST_DIR"), "/docs/stability.md");
    // The published package has no docs.
    let Ok(page) = std::fs::read_to_string(page) else {
        return;
    };
    let list = page
        .split_once("\n## The stable commands\n")
        .and_then(|(_, rest)| rest.split_once("\n## "))
        .expect("the section of the stable commands")
        .0;
    let items = list.lines().skip_while(|line| !line.starts_with("- "));
    let items: String = items.take_while(|line| !line.is_empty()).collect();
    let listed: BTreeSet<&str> = items.split('`').skip(1).step_by(2).collect();
    let stable: BTreeSet<&str> = STABLE.iter().map(|(name, _)| *name).collect();
    assert_eq!(listed, stable);
}
