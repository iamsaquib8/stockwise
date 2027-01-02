//! Every `stockwise <subcommand>` and long flag written in the docs must exist in the binary.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Commands with subcommands of their own.
const GROUPS: [&str; 7] = [
    "alert", "holdings", "vault", "signal", "screen", "order", "venue",
];

/// Subcommand names listed by `stockwise [command] --help`.
fn subcommands(command: &[&str]) -> BTreeSet<String> {
    let out = Command::new(env!("CARGO_BIN_EXE_stockwise"))
        .args(command)
        .arg("--help")
        // CI forces colour for the whole test run.
        .env_remove("CLICOLOR_FORCE")
        .env("NO_COLOR", "1")
        .output()
        .expect("run stockwise --help");
    let text = String::from_utf8(out.stdout).expect("help is UTF-8");
    text.lines()
        .skip_while(|l| *l != "Commands:")
        .skip(1)
        .take_while(|l| !l.is_empty())
        .filter_map(|l| l.split_whitespace().next().map(String::from))
        .collect()
}

/// Inline code spans and fenced code lines.
fn code(markdown: &str) -> Vec<&str> {
    let (mut out, mut fenced) = (Vec::new(), false);
    for line in markdown.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
        } else if fenced {
            out.push(line);
        } else {
            out.extend(line.split('`').skip(1).step_by(2));
        }
    }
    out
}

/// A bare word such as `vault`; flags, symbols, paths and placeholders are not.
fn word(token: &str) -> bool {
    !token.is_empty() && token.chars().all(|c| c.is_ascii_lowercase())
}

/// Commands gated behind optional Cargo features (e.g. `personal`).
fn feature_gated_disabled(first: &str, second: &str) -> bool {
    !cfg!(feature = "personal") && first == "holdings" && second == "tax"
}

fn unknown_commands(text: &str, top: &BTreeSet<String>) -> Vec<String> {
    let mut bad = Vec::new();
    for snippet in code(text) {
        let snippet = snippet.split('#').next().unwrap_or_default();
        let tokens: Vec<&str> = snippet.split_whitespace().collect();
        for (i, token) in tokens.iter().enumerate() {
            // The program name, however it is reached (`target/debug/stockwise`).
            if token.rsplit('/').next() != Some("stockwise") || token.starts_with("http") {
                continue;
            }
            let Some(&first) = tokens.get(i + 1).filter(|t| word(t)) else {
                continue;
            };
            if !top.contains(first) {
                bad.push(format!("stockwise {first}"));
            } else if GROUPS.contains(&first)
                && let Some(&second) = tokens.get(i + 2).filter(|t| word(t))
                && !feature_gated_disabled(first, second)
                && !subcommands(&[first]).contains(second)
            {
                bad.push(format!("stockwise {first} {second}"));
            }
        }
    }
    bad
}

/// Whether `stockwise <command>` cannot run without a value such as `<STRATEGY>`.
fn needs_a_value(command: &[&str]) -> bool {
    let out = Command::new(env!("CARGO_BIN_EXE_stockwise"))
        .args(command)
        .arg("--help")
        .env_remove("CLICOLOR_FORCE")
        .env("NO_COLOR", "1")
        .output()
        .expect("run stockwise --help");
    let text = String::from_utf8(out.stdout).expect("help is UTF-8");
    text.lines().any(|l| {
        if !l.starts_with("Usage:") || l.contains("<COMMAND>") {
            return false;
        }
        let mut prev = "";
        for tok in l.split_whitespace().skip(1) {
            if tok.starts_with('<') && !prev.starts_with('-') {
                return true;
            }
            prev = tok;
        }
        false
    })
}

/// Flags that `stockwise <command> --help` lists as options, and whether each takes a value.
fn flags(command: &[&str]) -> BTreeMap<String, bool> {
    let out = Command::new(env!("CARGO_BIN_EXE_stockwise"))
        .args(command)
        .arg("--help")
        .env_remove("CLICOLOR_FORCE")
        .env("NO_COLOR", "1")
        .output()
        .expect("run stockwise --help");
    String::from_utf8(out.stdout)
        .expect("help is UTF-8")
        .lines()
        // Descriptions mention other flags, so only lines that define one count.
        .filter(|l| l.trim_start().starts_with('-'))
        .flat_map(|l| {
            let tokens = l.split_whitespace();
            let names = tokens.clone().take_while(|t| t.starts_with('-'));
            let value = tokens.clone().nth(names.clone().count());
            let takes_value = value.is_some_and(|t| t.starts_with('<'));
            names.map(move |n| (n.trim_end_matches(',').to_string(), takes_value))
        })
        .collect()
}

/// Whether `tokens`, everything after the command, only hold options and their values.
fn only_options(tokens: &[&str], known: &BTreeMap<String, bool>) -> bool {
    let mut tokens = tokens.iter().map(|t| t.trim_start_matches('['));
    while let Some(token) = tokens.next() {
        if !token.starts_with('-') {
            return false;
        }
        if known.get(token) == Some(&true) {
            tokens.next();
        }
    }
    true
}

fn unknown_flags(text: &str, top: &BTreeSet<String>) -> Vec<String> {
    let mut cache = BTreeMap::new();
    let mut bad = Vec::new();
    for snippet in code(text) {
        let snippet = snippet.split('#').next().unwrap_or_default();
        let mut tokens = snippet
            .split_whitespace()
            .skip_while(|t| t.rsplit('/').next() != Some("stockwise"))
            .skip(1)
            .peekable();
        let Some(first) = tokens.next().filter(|t| top.contains(*t)) else {
            continue;
        };
        let mut command = vec![first];
        if GROUPS.contains(&first) {
            command.extend(tokens.next_if(|t| word(t)));
        }
        if command.len() == 2 && feature_gated_disabled(command[0], command[1]) {
            continue;
        }
        let name = command.join(" ");
        let (known, needs_a_value) = cache
            .entry(name.clone())
            .or_insert_with(|| (flags(&command), needs_a_value(&command)));
        let tokens: Vec<&str> = tokens
            .take_while(|t| !["|", ";", "&&"].contains(t))
            .collect();
        // Shown with an option but without its value, the example would fail.
        if *needs_a_value
            && !tokens.is_empty()
            && !tokens.contains(&"--help")
            && only_options(&tokens, known)
        {
            bad.push(format!("stockwise {name} without its value"));
        }
        for token in tokens {
            let flag = token.trim_start_matches('[').trim_end_matches([']', ',']);
            let flag = flag.split('=').next().unwrap_or_default();
            if flag.starts_with("--") && flag.len() > 2 && !known.contains_key(flag) {
                bad.push(format!("stockwise {name} {flag}"));
            }
        }
    }
    bad
}

/// Targets of the links in `markdown` that lead to a file of the repository.
fn linked_files(markdown: &str) -> Vec<&str> {
    let targets = markdown.split("](").skip(1);
    targets
        .filter_map(|rest| rest.split([')', ' ', '#']).next())
        .filter(|to| !to.is_empty() && !to.contains(':'))
        .collect()
}

/// On GitHub a link is followed from the page's own folder. `site/build.py` moves the pages and adapts
/// the links, so one that only works on the site is easy to miss.
#[test]
fn links_between_files_work_on_github() {
    assert_eq!(
        linked_files("[a](b.md#c) [d](#e) [f](https://g.h/i.md) ![j](../k.png)"),
        ["b.md", "../k.png"]
    );
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    // The published package leaves most files out.
    if !root.join("ROADMAP.md").exists() {
        return;
    }
    let mut all = pages(root);
    // Its links are those of the site.
    all.retain(|page| !page.ends_with("site/index.md"));
    all.extend(["ROADMAP.md", "DISCLAIMER.md", "SECURITY.md"].map(|page| root.join(page)));
    let examples = std::fs::read_dir(root.join("examples")).unwrap();
    all.extend(examples.map(|e| e.unwrap().path().join("README.md")));
    let mut bad = Vec::new();
    for page in all.iter().filter(|page| page.exists()) {
        let text = std::fs::read_to_string(page).unwrap();
        let folder = page.parent().unwrap();
        let gone = linked_files(&text).into_iter();
        let gone = gone.filter(|to| !folder.join(to).exists());
        bad.extend(gone.map(|to| format!("{}: {to}", page.display())));
    }
    assert!(bad.is_empty(), "links to nothing:\n{}", bad.join("\n"));
}

fn pages(root: &Path) -> Vec<PathBuf> {
    let mut pages: Vec<PathBuf> = ["README.md", "CONTRIBUTING.md", "AGENTS.md", "site/index.md"]
        .iter()
        .map(|p| root.join(p))
        .collect();
    let docs = std::fs::read_dir(root.join("docs")).expect("docs/");
    pages.extend(
        docs.map(|e| e.expect("docs entry").path())
            .filter(|p| p.extension().is_some_and(|x| x == "md")),
    );
    // Read from the list of directories, so a new skill is checked too.
    let skills = std::fs::read_dir(root.join("skills")).into_iter().flatten();
    pages.extend(skills.map(|e| e.expect("skills entry").path().join("SKILL.md")));
    pages
}

#[test]
fn docs_name_only_real_commands() {
    let top = subcommands(&[]);
    assert!(top.contains("backtest"), "could not read --help: {top:?}");
    assert_eq!(
        unknown_commands("`stockwise quote X` and `stockwise order amend`", &top),
        ["stockwise quote", "stockwise order amend"]
    );

    assert_eq!(
        unknown_flags("`stockwise vault pull X --from D --symbol Y`", &top),
        ["stockwise vault pull --symbol"]
    );
    assert_eq!(
        unknown_flags(
            "`stockwise backtest --fill close`, `stockwise watch --stream`",
            &top
        ),
        ["stockwise backtest without its value"]
    );
    let options_first = "`stockwise backtest --json sma-cross --symbols AAPL` \
                         `stockwise backtest --fill close sma-cross`";
    assert!(unknown_flags(options_first, &top).is_empty());

    let mut bad = Vec::new();
    // The published package leaves most pages out.
    for page in pages(Path::new(env!("CARGO_MANIFEST_DIR"))) {
        let Ok(text) = std::fs::read_to_string(&page) else {
            continue;
        };
        bad.extend(
            unknown_commands(&text, &top)
                .into_iter()
                .chain(unknown_flags(&text, &top))
                .map(|c| format!("{}: {c}", page.display())),
        );
    }
    assert!(
        bad.is_empty(),
        "unknown commands or flags:\n{}",
        bad.join("\n")
    );
}
