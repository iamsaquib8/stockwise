//! The MCP listing files at the repository root must describe this server.

use serde_json::Value;
use stockwise_mcp::all_tools;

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
    assert_eq!(listed, served);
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
