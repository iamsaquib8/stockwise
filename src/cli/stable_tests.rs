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
    ("report", "--month= --no-open --daily"),
    ("statusbar", "--format= --pct-only --portfolio --paper"),
    (
        "holdings import",
        "--broker= --match= --yes --password-stdin --password-keyring=",
    ),
    (
        "holdings trades",
        "--broker= --yes --password-stdin --password-keyring=",
    ),
    ("holdings returns", "--from= --to= --daily"),
    ("vault pull", "--file= --resolution= --from= --to="),
    ("vault record", "--duration-secs="),
    (
        "vault import",
        "--split-adjusted= --currency= --resolution= --replace",
    ),
    ("vault ls", "--own"),
    ("vault verify", "--symbol= --own"),
    ("vault check", "--file= --own"),
    ("vault export", "--format= --out="),
    (
        "backtest",
        "--walkforward --cpcv --monte-carlo= --fill= --slippage= --max-volume= --price-limits= \
         --dividends= --size= --cash= --symbols= --file= --from= --to= --resolution= --report= \
         --force --own-prices",
    ),
    ("tested", "--symbols= --strategy= --all"),
    (
        "signal check",
        "--symbols= --group= --file= --from= --no-log --tell-changes",
    ),
    ("signal list", "--symbols= --strategy= --all"),
    ("signal score", "--strategy="),
    (
        "run",
        "--status --paper --symbols= --file= --resolution= --size= --once --wait=",
    ),
    ("pause", ""),
    ("resume", ""),
    ("compare", "--symbols= --resolution= --size= --from="),
    ("order buy", "--limit= --stop= --note= --dry-run --intraday"),
    (
        "order sell",
        "--limit= --stop= --note= --dry-run --intraday",
    ),
    ("order cancel", ""),
    ("order status", "--order-id="),
    ("order positions", ""),
    ("order note", ""),
    ("order trades", "--strategy= --symbols= --from= --to="),
    ("order currency", ""),
    ("order rename", "--yes"),
    ("order account new", ""),
    ("order check", ""),
    ("alert check", "--dry-run"),
    ("alert set", ""),
    ("alert forget", ""),
    ("alert test", ""),
    ("venue ls", ""),
    ("venue login", ""),
    ("venue status", ""),
    ("venue test", ""),
    ("mcp", "--transport= --port= --read-only"),
    ("folder", ""),
    ("folder copy", "--recorded"),
    ("connect", "--list --read-only"),
];

/// Commands that are intentionally not stable (experimental).
const EXCLUDED_COMMANDS: &[&str] = &[
    "order confirm",
    "holdings rebalance",
    "holdings risk",
    #[cfg(feature = "personal")]
    "holdings tax",
    "holdings income",
    #[cfg(feature = "personal")]
    "ipo list",
    #[cfg(feature = "personal")]
    "ipo show",
    #[cfg(feature = "personal")]
    "ipo analyze",
    #[cfg(feature = "personal")]
    "ipo import",
    "screen check",
    "screen list",
    "screen score",
    "screen figures import",
    "screen figures list",
    "order queue list",
    "order queue approve",
    "order queue reject",
    "watchlist ls",
    "watchlist show",
    "watchlist note",
    "watchlist create",
    "watchlist add",
    "watchlist remove",
    "watchlist delete",
    "watchlist rename",
    "watchlist move",
    "options expiries",
    "options chain",
    "options future",
];

/// Options on stable commands that are intentionally excluded (experimental, deprecated, or hidden).
const EXCLUDED_OPTIONS: &[(&str, &str)] = &[
    ("vault pull", "--source= --market="),
    ("backtest", "--source= --grid= --max-pbo="),
    ("run", "--live --yes-live --headless --propose"),
];

/// The options of every command.
const EVERYWHERE: &str = "--watch= --config= --data-dir= --account= --json --csv --output-version=";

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

fn collect_commands(cmd: &clap::Command, prefix: &str, out: &mut Vec<(String, BTreeSet<String>)>) {
    let subs: Vec<_> = cmd
        .get_subcommands()
        .filter(|s| s.get_name() != "help")
        .collect();
    if subs.is_empty() || !cmd.is_subcommand_required_set() && !prefix.is_empty() {
        out.push((prefix.to_string(), options(cmd)));
    }
    for sub in subs {
        let name = if prefix.is_empty() {
            sub.get_name().to_string()
        } else {
            format!("{prefix} {}", sub.get_name())
        };
        collect_commands(sub, &name, out);
    }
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
fn every_command_and_option_is_classified() {
    let top = Cli::command();
    let global: BTreeSet<String> = EVERYWHERE.split_whitespace().map(String::from).collect();
    let actual_global = options(&top);
    assert_eq!(
        actual_global, global,
        "global options drifted from EVERYWHERE"
    );

    let stable_map: std::collections::BTreeMap<&str, BTreeSet<String>> = STABLE
        .iter()
        .map(|(name, opts)| (*name, opts.split_whitespace().map(String::from).collect()))
        .collect();
    let excluded_cmds: BTreeSet<&str> = EXCLUDED_COMMANDS.iter().copied().collect();
    let excluded_opts: std::collections::BTreeMap<&str, BTreeSet<String>> = EXCLUDED_OPTIONS
        .iter()
        .map(|(name, opts)| (*name, opts.split_whitespace().map(String::from).collect()))
        .collect();

    let mut actual = Vec::new();
    collect_commands(&top, "", &mut actual);
    for (name, opts) in actual {
        if excluded_cmds.contains(name.as_str()) {
            continue;
        }
        let promised = stable_map.get(name.as_str()).unwrap_or_else(|| {
            panic!("`stockwise {name}` is in Cli but neither in STABLE nor EXCLUDED_COMMANDS")
        });
        let allowed_excluded = excluded_opts.get(name.as_str());
        let extra: Vec<_> = opts
            .iter()
            .filter(|o| {
                !promised.contains(*o) && !allowed_excluded.is_some_and(|ex| ex.contains(*o))
            })
            .collect();
        assert!(
            extra.is_empty(),
            "`stockwise {name}` has unclassified options: {extra:?}"
        );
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
