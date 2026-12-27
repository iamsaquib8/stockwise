//! An app of any protocol version that the library knows can list the tools, call one and read a
//! resource, over stdio and over HTTP. Offline.

mod common;

use common::{TempDir, offline};
use rmcp::model::ProtocolVersion;
use serde_json::{Value, json};
use std::time::Duration;
use stockwise_mcp::{StockWiseMcpServer, TOOL_NAMES};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const RISK: &str = "stockwise://risk/state";

/// What an app of `version` sends, in order. Up to 2025-11-25 it says hello first. Later it names its
/// version in each request instead.
fn conversation(version: &ProtocolVersion) -> Vec<Value> {
    let mut requests = Vec::new();
    if version.has_initialize() {
        let hello = json!({
            "protocolVersion": version.as_str(),
            "capabilities": {},
            "clientInfo": { "name": "test", "version": "0" },
        });
        requests.push(("initialize", hello));
    } else {
        requests.push(("server/discover", json!({})));
    }
    requests.extend([
        ("tools/list", json!({})),
        (
            "tools/call",
            json!({ "name": "list_strategies", "arguments": {} }),
        ),
        ("resources/read", json!({ "uri": RISK })),
        (
            "tools/call",
            json!({ "name": "get_quote", "arguments": {} }),
        ),
    ]);
    let numbered = requests.into_iter().enumerate();
    numbered
        .map(|(id, (method, mut params))| {
            if !version.has_initialize() {
                params["_meta"] = json!({
                    "io.modelcontextprotocol/protocolVersion": version.as_str(),
                    "io.modelcontextprotocol/clientInfo": { "name": "test", "version": "0" },
                    "io.modelcontextprotocol/clientCapabilities": {},
                });
            }
            json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
        })
        .collect()
}

fn ready() -> Value {
    json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })
}

/// `answers` are those to [`conversation`].
fn check(version: &ProtocolVersion, answers: &[Value]) {
    let [hello, tools, strategies, risk, refused] = answers else {
        panic!("{version}: {answers:?}");
    };
    if version.has_initialize() {
        let result = &hello["result"];
        assert_eq!(result["protocolVersion"], version.as_str(), "{hello}");
        assert_eq!(result["serverInfo"]["name"], "stockwise", "{hello}");
    } else {
        let known = hello["result"]["supportedVersions"].as_array().unwrap();
        assert!(known.contains(&json!(version.as_str())), "{hello}");
        for answer in answers {
            assert_eq!(answer["result"]["resultType"], "complete", "{answer}");
        }
    }
    let tools = tools["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, TOOL_NAMES, "{version}");

    let content = &strategies["result"]["structuredContent"];
    assert!(content["built_in"].is_array(), "{version}: {strategies}");
    // Older apps only know the text.
    let text = strategies["result"]["content"][0]["text"].as_str().unwrap();
    assert_eq!(&serde_json::from_str::<Value>(text).unwrap(), content);

    let text = risk["result"]["contents"][0]["text"].as_str().unwrap();
    let limits: Value = serde_json::from_str(text).unwrap();
    assert!(text.contains("kill_switch"), "{version}: {limits}");

    // Bad arguments are a result that the model can read, not a broken call.
    assert_eq!(refused["result"]["isError"], true, "{version}: {refused}");
    let why = &refused["result"]["structuredContent"];
    assert_eq!(why["code"], "invalid_input", "{version}: {refused}");
    assert!(why["message"].as_str().unwrap().contains("`symbol`"));
    // What apps read before there was a code, in the same place and also as text.
    assert_eq!(why["error"], why["message"], "{version}: {refused}");
    let text = refused["result"]["content"][0]["text"].as_str().unwrap();
    assert_eq!(&serde_json::from_str::<Value>(text).unwrap(), why);
}

async fn over_stdio(server: StockWiseMcpServer, version: &ProtocolVersion) -> Vec<Value> {
    let (client, end) = tokio::io::duplex(1 << 16);
    tokio::spawn(async move {
        let running = rmcp::serve_server(server, tokio::io::split(end)).await;
        let _ = running.unwrap().waiting().await;
    });
    let (read, mut write) = tokio::io::split(client);
    let mut lines = BufReader::new(read).lines();
    let mut answers = Vec::new();
    for request in conversation(version) {
        write
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        let line = tokio::time::timeout(Duration::from_secs(20), lines.next_line()).await;
        let line = line.expect("no answer in time").unwrap().unwrap();
        let answer: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(answer["id"], request["id"], "{answer}");
        if request["method"] == "initialize" {
            let line = format!("{}\n", ready());
            write.write_all(line.as_bytes()).await.unwrap();
        }
        answers.push(answer);
    }
    answers
}

async fn over_http(url: &str, version: &ProtocolVersion) -> Vec<Value> {
    let http = reqwest::Client::new();
    let mut session = None;
    let mut answers = Vec::new();
    for request in conversation(version) {
        let hello = request["method"] == "initialize";
        for message in std::iter::once(request).chain(hello.then(ready)) {
            let mut post = http
                .post(url)
                .header("Accept", "application/json, text/event-stream")
                .json(&message);
            if !hello || session.is_some() {
                post = post.header("MCP-Protocol-Version", version.as_str());
            }
            if let Some(session) = &session {
                post = post.header("Mcp-Session-Id", session);
            }
            if !version.has_initialize() {
                let params = &message["params"];
                post = post.header("Mcp-Method", message["method"].as_str().unwrap());
                if let Some(name) = params["name"].as_str().or(params["uri"].as_str()) {
                    post = post.header("Mcp-Name", name);
                }
            }
            let answer = post.send().await.unwrap();
            assert!(answer.status().is_success(), "{version}: {answer:?}");
            if let Some(id) = answer.headers().get("mcp-session-id") {
                assert!(version.has_initialize(), "no sessions since 2026-07-28");
                session = Some(id.to_str().unwrap().to_string());
            }
            if message["id"].is_null() {
                continue;
            }
            let body = answer.text().await.unwrap();
            let events = body.lines().filter_map(|l| l.strip_prefix("data:"));
            let mut messages = events
                .chain([body.as_str()])
                .filter_map(|text| serde_json::from_str::<Value>(text).ok());
            let own = messages.find(|m| m["id"] == message["id"]);
            answers.push(own.unwrap_or_else(|| panic!("{version}: {body}")));
        }
    }
    answers
}

#[tokio::test]
async fn apps_of_every_protocol_version_work_over_stdio() {
    let dir = TempDir::new();
    let server = StockWiseMcpServer::new(offline(&dir));
    for version in ProtocolVersion::KNOWN_VERSIONS {
        check(version, &over_stdio(server.clone(), version).await);
    }
}

#[tokio::test]
async fn apps_of_every_protocol_version_work_over_http_at_the_same_time() {
    let dir = TempDir::new();
    let free = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = free.local_addr().unwrap().port();
    drop(free);
    let server = StockWiseMcpServer::new(offline(&dir));
    tokio::spawn(async move { stockwise_mcp::serve_http(server, port).await.unwrap() });
    for _ in 0..200 {
        let up = tokio::net::TcpStream::connect(("127.0.0.1", port)).await;
        if up.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let url = format!("http://127.0.0.1:{port}/mcp");
    let asked: Vec<_> = ProtocolVersion::KNOWN_VERSIONS
        .iter()
        .map(|version| {
            let url = url.clone();
            tokio::spawn(async move { check(version, &over_http(&url, version).await) })
        })
        .collect();
    for one in asked {
        one.await.unwrap();
    }
}
