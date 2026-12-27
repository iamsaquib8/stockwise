//! AI apps never see what the user's broker holds, also when the settings show it on the desk, in
//! `watch --portfolio` and on the dashboard. The real program, with an OpenAlgo server that only counts.
#![cfg(unix)]

#[allow(dead_code)]
mod offline;

use offline::offline;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The only places where the program may read the holdings or put the broker before the free sources.
const READERS: [&str; 2] = ["src/cli/broker.rs", "src/cli/openalgo.rs"];

/// Every Rust file below `folder`, without tests.
fn sources(folder: &Path, found: &mut Vec<(String, String)>) {
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, found);
        } else if path.extension().is_some_and(|e| e == "rs") {
            found.push((
                path.to_string_lossy().replace('\\', "/"),
                std::fs::read_to_string(&path).unwrap(),
            ));
        }
    }
}

#[test]
fn the_ai_server_has_no_code_that_reads_a_brokers_holdings_or_quotes() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut server = Vec::new();
    sources(&root.join("crates/stockwise-mcp/src"), &mut server);
    assert!(server.len() > 5);
    for (path, text) in &server {
        for word in [
            "OpenAlgoVenue",
            "BrokerQuotes",
            "with_broker",
            "fetch_quote_and_source",
            ".holdings()",
            "open_execution_venue",
        ] {
            assert!(!text.contains(word), "{path} uses {word}");
        }
    }
    // The program starts the server with the free sources and gives it nothing of the broker.
    let runtime = std::fs::read_to_string(root.join("src/cli/runtime.rs")).unwrap();
    for name in ["pub async fn run_mcp(", "pub(super) fn mcp_context("] {
        let start = runtime.find(name).unwrap();
        let end = start + runtime[start..].find("\n}\n").unwrap();
        let body = &runtime[start..end];
        assert!(!body.contains("broker"), "{name} uses the broker");
    }
    let mut program = Vec::new();
    sources(&root.join("src"), &mut program);
    for (path, text) in &program {
        let reads = text.contains(".holdings().await") || text.contains(".with_broker(");
        let known =
            READERS.iter().any(|known| path.ends_with(known)) || path.ends_with("_tests.rs");
        assert!(!reads || known, "{path} reads from the broker");
    }
}

#[test]
fn no_tool_and_no_resource_asks_the_broker() {
    let asked = Arc::new(AtomicUsize::new(0));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let counted = Arc::clone(&asked);
    std::thread::spawn(move || {
        for socket in listener.incoming().flatten() {
            counted.fetch_add(1, Ordering::SeqCst);
            let _ = (&socket).read(&mut [0; 1024]);
        }
    });

    let home = std::env::temp_dir().join(format!("stockwise-mcp-broker-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let settings = home.join("stockwise.toml");
    let text = format!(
        "quotes = \"openalgo\"\n[brokers.openalgo]\nurl = \"{url}\"\nholdings = true\n\
         [practice_orders]\nalpaca = true\n"
    );
    std::fs::write(&settings, text).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
    let mut server = offline(&mut command)
        .args(["mcp", "--config"])
        .arg(&settings)
        .current_dir(&home)
        .env("HOME", &home)
        .env("STOCKWISE_DATA_DIR", home.join("data"))
        .env("STOCKWISE_TEST_NO_STREAM", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = server.stdin.take().unwrap();
    let mut lines = BufReader::new(server.stdout.take().unwrap()).lines();
    let mut id = 0;
    let mut ask = |method: &str, params: Value| -> Value {
        id += 1;
        let request = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(input, "{request}").unwrap();
        loop {
            let line = lines.next().expect("an answer").unwrap();
            let answer: Value = serde_json::from_str(&line).unwrap();
            if answer["id"] == id {
                if id == 1 {
                    let ready = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
                    writeln!(input, "{ready}").unwrap();
                }
                return answer;
            }
        }
    };
    ask(
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "test", "version": "0" },
        }),
    );
    let mut said = String::new();
    let tools = ask("tools/list", json!({}))["result"]["tools"].clone();
    let tools = tools.as_array().unwrap();
    // Those that prepare a practice order are there too. They only write a file, and a person sends it.
    assert!(tools.iter().any(|t| t["name"] == "stage_practice_order"));
    assert!(tools.len() > 10);
    for tool in tools {
        // It looks into the keyring of the system, which a test must not do. It only says which connectors
        // have a key.
        if tool["name"] == "list_venues" {
            continue;
        }
        // Every other tool, about an Indian share where it takes one. A refusal is an answer too.
        let mut arguments = json!({});
        for (name, _) in tool["inputSchema"]["properties"]
            .as_object()
            .into_iter()
            .flatten()
        {
            arguments[name] = match name.as_str() {
                "symbol" => json!("RELIANCE.NS"),
                "symbols" => json!(["RELIANCE.NS"]),
                "side" => json!("buy"),
                "qty" => json!("1"),
                "strategy" => json!("sma-cross"),
                _ => continue,
            };
        }
        let answer = ask(
            "tools/call",
            json!({ "name": tool["name"], "arguments": arguments }),
        );
        said += &answer.to_string();
    }
    let mut uris: Vec<String> = vec!["stockwise://quote/RELIANCE.NS".into()];
    let listed = ask("resources/list", json!({}));
    let listed = listed["result"]["resources"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(!listed.is_empty());
    uris.extend(
        listed
            .iter()
            .map(|r| r["uri"].as_str().unwrap().to_string()),
    );
    for uri in uris {
        said += &ask("resources/read", json!({ "uri": uri })).to_string();
    }
    assert_eq!(asked.load(Ordering::SeqCst), 0, "{said}");
    // Without a key in the keyring the server would get no request anyway. But whatever uses the broker then
    // says that OpenAlgo has no key, and that must not be here either.
    assert!(said.contains("RELIANCE"), "{said}");
    assert!(!said.to_lowercase().contains("openalgo"), "{said}");
    server.kill().unwrap();
    server.wait().unwrap();
    std::fs::remove_dir_all(&home).unwrap();
}
