//! Every `stockwise <subcommand>` written in the docs must exist in the binary.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Commands with subcommands of their own.
const GROUPS: [&str; 3] = ["vault", "order", "venue"];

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
                && !subcommands(&[first]).contains(second)
            {
                bad.push(format!("stockwise {first} {second}"));
            }
        }
    }
    bad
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

    let mut bad = Vec::new();
    // The published package leaves most pages out.
    for page in pages(Path::new(env!("CARGO_MANIFEST_DIR"))) {
        let Ok(text) = std::fs::read_to_string(&page) else {
            continue;
        };
        bad.extend(
            unknown_commands(&text, &top)
                .into_iter()
                .map(|c| format!("{}: {c}", page.display())),
        );
    }
    assert!(bad.is_empty(), "unknown commands:\n{}", bad.join("\n"));
}
