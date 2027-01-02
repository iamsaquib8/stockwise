//! The MCP listing files at the repository root must describe this server.

use std::collections::BTreeSet;

use serde_json::Value;
use stockwise_mcp::{SKILLS, all_tools};

fn read(path: &str) -> Value {
    let path = format!("{}/../../{path}", env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{path}: {e}"))
}

#[test]
fn mcpb_manifest_lists_the_server_tools() {
    let listed: Vec<(String, String)> = read("packaging/mcpb/manifest.json")["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|t| {
            let field = |key: &str| t[key].as_str().expect("string field").to_owned();
            (field("name"), field("description"))
        })
        .collect();
    let served: Vec<(String, String)> = all_tools()
        .into_iter()
        .map(|t| {
            let description = t.description.expect("tool description");
            (t.name.into_owned(), description.into_owned())
        })
        .collect();
    #[cfg(not(feature = "personal"))]
    assert_eq!(listed, served);
    #[cfg(feature = "personal")]
    {
        let listed_names: Vec<&str> = listed.iter().map(|(n, _)| n.as_str()).collect();
        let served_names: Vec<&str> = served.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(listed_names, served_names);
        for ((name, want), (_, got)) in listed.iter().zip(served.iter()) {
            if name == "find_symbol" {
                assert!(
                    got.contains("Yahoo Finance")
                        && got.contains("AMFI")
                        && got.contains("Numeric BSE scrip codes are not mapped directly by Yahoo"),
                    "{got}"
                );
            } else {
                assert_eq!(want, got, "{name}");
            }
        }
    }
}

#[test]
fn server_json_matches_the_crate_version() {
    let version = env!("CARGO_PKG_VERSION");
    let server = read("server.json");
    assert_eq!(server["version"], version);
    for package in server["packages"].as_array().expect("packages array") {
        match package["registryType"].as_str() {
            Some("cargo") => assert_eq!(package["version"], version),
            // An OCI package carries its version in the image tag.
            Some("oci") => {
                let identifier = package["identifier"].as_str().expect("identifier");
                assert!(identifier.ends_with(&format!(":{version}")), "{identifier}");
            }
            other => panic!("no version check for package type {other:?}"),
        }
    }
}

#[test]
fn skills_name_every_tool_under_what_it_does() {
    let (mut reads, mut changes) = (BTreeSet::new(), BTreeSet::new());
    for tool in all_tools() {
        let hints = tool.annotations.expect("annotations");
        if hints.read_only_hint == Some(true) {
            reads.insert(tool.name.into_owned());
        } else {
            changes.insert(tool.name.into_owned());
        }
    }
    let (mut listed_reads, mut listed_changes) = (BTreeSet::new(), BTreeSet::new());
    for (skill, text) in SKILLS {
        let spans = |line: &'static str| {
            text.lines()
                .filter_map(move |l| l.strip_prefix(line))
                .flat_map(|l| l.split('`').skip(1).step_by(2))
                .map(String::from)
        };
        listed_reads.extend(spans("- Only read: "));
        listed_changes.extend(spans("- Change local data: "));
        // Names elsewhere in the text must be real too.
        for span in text.split('`').skip(1).step_by(2) {
            let verbs = [
                "get_", "list_", "vault_", "run_", "preview_", "place_", "cancel_", "stage_",
            ];
            if verbs.iter().any(|v| span.starts_with(v)) {
                assert!(
                    reads.contains(span)
                        || changes.contains(span)
                        || stockwise_mcp::staged::TOOL_NAMES.contains(&span),
                    "{skill} names a tool the server lacks: {span}"
                );
            }
        }
    }
    assert_eq!(listed_reads, reads, "`Only read` lines");
    assert_eq!(listed_changes, changes, "`Change local data` lines");
}
