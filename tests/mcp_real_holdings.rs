//! An AI app reads the user's real shares only after a line in the user's own settings file, and nothing else
//! ever shows them. The real program with imported files that have a name, a client code and order ids. Offline,
//! made-up data.
#![cfg(unix)]

mod offline;

use offline::offline;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

const HOLDINGS: &str = "\
Name,PAT MADEUP,,
Unique Client Code,7700112233,,
Holdings statement for stocks as on 20-10-2026,,,
Stock Name,ISIN,Quantity,Average buy price
ZEPHYR WORKS LIMITED,INE021A01026,4711,\"2,410.04\"
";
const ORDERS: &str = "\
Name,PAT MADEUP,,,,,,,,
Unique Client Code,7700112233,,,,,,,,
Order history for stocks from 01-01-2026 to 31-03-2026,,,,,,,,,
Stock name,Symbol,ISIN,Type,Quantity,Value,Exchange,Exchange Order Id,Execution date and time,Order status
ZEPHYR WORKS LIMITED,ZEPHYRW,INE021A01026,BUY,4000,8000000,NSE,1100000000098765,16-03-2026 10:15 AM,Executed
ZEPHYR WORKS LIMITED,ZEPHYRW,INE021A01026,BUY,711,1500000,NSE,1100000000098766,17-03-2026 11:15 AM,Executed
";
/// What must never be in an answer, also not when the user allows the tools.
const NEVER: [&str; 6] = [
    "PAT",
    "7700112233",
    "98765",
    "98766",
    "INE021A01026",
    "ZEPHYR WORKS",
];
/// The share and its quantities, which only the three tools may name. `TYPEDUP` is in the settings file.
const SHARES: [&str; 5] = ["ZEPHYRW", "4711", "4000", "TYPEDUP", "8181"];
const TOOLS: [&str; 3] = ["get_real_holdings", "get_real_trades", "get_real_returns"];
const ON: &str = "[ai_apps]\nreal_holdings = true\n";
const LOT: &str = "[[lots]]\nsymbol = \"TYPEDUP.NS\"\nqty = \"8181\"\nunit_cost = \"10\"\n";

struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// What the server said while an app used everything it offers.
struct Said {
    tools: Vec<String>,
    /// The answers of the three tools, or the errors.
    real: Vec<Value>,
    /// All other answers and what it printed.
    others: String,
}

impl Home {
    /// A home folder with an import, and `settings` as the user's own settings file.
    fn new(tag: &str, settings: &str) -> Self {
        let name = format!("stockwise-mcp-real-{tag}-{}", std::process::id());
        let home = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("work")).unwrap();
        let home = Self(home.canonicalize().unwrap());
        for (what, name, text) in [("import", "h.csv", HOLDINGS), ("trades", "o.csv", ORDERS)] {
            std::fs::write(home.0.join("work").join(name), text).unwrap();
            let mut args = vec!["holdings", what, name, "--broker", "groww", "--yes"];
            if what == "import" {
                args.extend(["--match", "INE021A01026=ZEPHYRW.NS"]);
            }
            let out = home.command().args(args).output().unwrap();
            assert!(out.status.success(), "{out:?}");
        }
        std::fs::write(home.own(), settings).unwrap();
        home
    }

    /// The user's own settings file.
    fn own(&self) -> PathBuf {
        let folder = if cfg!(target_os = "macos") {
            "Library/Application Support"
        } else {
            ".config"
        };
        self.0.join(folder).join("stockwise/config.toml")
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
        command
            .current_dir(self.0.join("work"))
            .env("HOME", &self.0)
            .env("STOCKWISE_TEST_NO_STREAM", "1");
        for name in [
            "STOCKWISE_DATA_DIR",
            "XDG_DATA_HOME",
            "XDG_CONFIG_HOME",
            "XDG_CACHE_HOME",
        ] {
            command.env_remove(name);
        }
        offline(&mut command);
        command
    }

    fn use_everything(&self, options: &[&str]) -> Said {
        let mut server = self
            .command()
            .arg("mcp")
            .args(options)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = server.stdin.take().unwrap();
        let mut lines = BufReader::new(server.stdout.take().unwrap()).lines();
        let mut errors = server.stderr.take().unwrap();
        let printed = std::thread::spawn(move || {
            let mut text = String::new();
            errors.read_to_string(&mut text).unwrap();
            text
        });
        let mut id = 0;
        let mut ask = |method: &str, params: Value| -> Value {
            id += 1;
            let request = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
            writeln!(input, "{request}").unwrap();
            loop {
                let line = lines.next().expect("an answer").unwrap();
                let answer: Value = serde_json::from_str(&line).unwrap();
                if answer["id"] == id {
                    return answer;
                }
            }
        };
        let client = json!({ "name": "test", "version": "0" });
        let hello = ask(
            "initialize",
            json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": client }),
        );
        let mut others = hello.to_string();
        let listed = ask("tools/list", json!({}))["result"]["tools"].take();
        let listed = listed.as_array().unwrap().clone();
        let mut tools = Vec::new();
        for tool in &listed {
            let name = tool["name"].as_str().unwrap();
            tools.push(name.to_string());
            // The first looks into the keyring of the system. The others are asked below.
            if name == "list_venues" || TOOLS.contains(&name) {
                continue;
            }
            others += &tool.to_string();
            let known = tool["inputSchema"]["properties"].as_object().unwrap();
            let mut arguments = json!({});
            for (key, value) in [
                ("symbol", "AAPL"),
                ("symbols", "AAPL"),
                ("side", "buy"),
                ("qty", "1"),
                ("strategy", "sma-cross"),
                ("order_id", "x"),
            ] {
                let either = key == "symbols" && known.contains_key("symbol");
                if known.contains_key(key) && !either {
                    arguments[key] = value.into();
                }
            }
            let call = json!({ "name": name, "arguments": arguments });
            others += &ask("tools/call", call).to_string();
        }
        let resources = ask("resources/list", json!({}))["result"]["resources"].take();
        for resource in resources.as_array().unwrap() {
            others += &ask("resources/read", json!({ "uri": resource["uri"] })).to_string();
        }
        let real = TOOLS.map(|name| {
            let arguments = match name {
                "get_real_trades" => json!({ "symbol": "ZEPHYRW.NS" }),
                _ => json!({}),
            };
            ask(
                "tools/call",
                json!({ "name": name, "arguments": arguments }),
            )
        });
        drop(input);
        server.wait().unwrap();
        others += &printed.join().unwrap();
        Said {
            tools,
            real: real.to_vec(),
            others,
        }
    }
}

fn lacks(said: &str, words: &[&str]) {
    for word in words {
        assert!(!said.contains(word), "{word}: {said}");
    }
}

#[test]
fn without_the_line_no_app_can_tell_that_there_are_real_shares() {
    for (tag, own, options) in [
        ("none", LOT.to_string(), &[][..]),
        (
            "off",
            format!("{LOT}[ai_apps]\nreal_holdings = false\n"),
            &[],
        ),
        // For reading only is no yes to seeing them.
        ("read", LOT.to_string(), &["--read-only"]),
    ] {
        let home = Home::new(tag, &own);
        let said = home.use_everything(options);
        assert!(said.tools.len() > 10);
        assert!(said.tools.iter().all(|t| !t.contains("real")), "{tag}");
        lacks(&said.others, &NEVER);
        lacks(&said.others, &SHARES);
        lacks(&said.others, &["get_real_", "ai_apps", "real_holdings"]);
        for refused in &said.real {
            assert_eq!(refused["error"]["code"], -32601, "{tag}: {refused}");
            lacks(&refused.to_string(), &["holdings", "imported"]);
        }
    }
}

/// `./stockwise.toml` and a file named with `--config` may have come with a folder from somebody else.
#[test]
fn a_settings_file_that_is_not_the_users_own_cannot_switch_it_on() {
    let home = Home::new("other", LOT);
    let other = home.0.join("work/stockwise.toml");
    std::fs::write(&other, format!("{LOT}{ON}")).unwrap();
    for options in [&[][..], &["--config", other.to_str().unwrap()]] {
        let said = home.use_everything(options);
        assert!(said.tools.iter().all(|t| !t.contains("real")));
        assert!(said.others.contains("counts only in the `config.toml`"));
        lacks(&said.others, &SHARES);
    }
}

#[test]
fn with_the_line_the_three_tools_show_the_shares_and_no_other_does() {
    let home = Home::new("on", &format!("{LOT}{ON}"));
    let said = home.use_everything(&[]);
    for tool in TOOLS {
        assert!(said.tools.iter().any(|t| t == tool), "{tool}");
    }
    // For reading only they are there too, with the same answers, and no order tool comes with them.
    let account = home.own().with_file_name("paper.db");
    let account = if cfg!(target_os = "macos") {
        account
    } else {
        home.0.join(".local/share/stockwise/paper.db")
    };
    let before = std::fs::read(&account).expect("the paper account of the first app");
    let only_reads = home.use_everything(&["--read-only"]);
    assert!(before == std::fs::read(&account).unwrap(), "it has changed");
    let mut left = said.tools.clone();
    left.retain(|tool| {
        ![
            "place_paper_order",
            "cancel_paper_order",
            "create_watchlist",
            "add_to_watchlist",
            "remove_from_watchlist",
            "delete_watchlist",
        ]
        .contains(&tool.as_str())
    });
    assert_eq!(only_reads.tools, left);
    let content = |answer: &Value| answer["result"]["structuredContent"].clone();
    for (one, other) in only_reads.real.iter().zip(&said.real) {
        assert_eq!(content(one), content(other));
    }
    lacks(&only_reads.others, &NEVER);
    lacks(&only_reads.others, &SHARES);
    lacks(&said.others, &NEVER);
    lacks(&said.others, &SHARES);

    let [holdings, trades, returns] = &said.real[..] else {
        panic!("three answers");
    };
    let shares = &holdings["result"]["structuredContent"]["shares"];
    let held: Vec<(&str, &str)> = shares
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["symbol"].as_str().unwrap(),
                s["quantity"].as_str().unwrap(),
            )
        })
        .collect();
    // Typed ones and imported ones, as `watch --portfolio` shows them. Offline they have no value.
    let both = [("AUTO:TYPEDUP.NS", "8181"), ("AUTO:ZEPHYRW.NS", "4711")];
    assert_eq!(held, both, "{holdings}");
    assert!(shares[0]["value"].is_null(), "{holdings}");
    let trades = &trades["result"]["structuredContent"];
    assert_eq!(trades["total"], 2, "{trades}");
    assert_eq!(trades["trades"][1]["day"], "2026-03-16");
    assert_eq!(trades["trades"][1]["quantity"], "4000");
    // Without prices there is no result, and the error names nothing.
    let why = &returns["result"]["structuredContent"];
    assert!(why["message"].is_string(), "{returns}");
    lacks(&why.to_string(), &SHARES);
    let home_path = home.0.to_str().unwrap();
    for answer in &said.real {
        lacks(&answer.to_string(), &NEVER);
        lacks(
            &answer.to_string(),
            &[home_path, ".csv", ".json", "config.toml"],
        );
    }
}

#[test]
fn over_http_they_are_not_there_also_with_the_line() {
    for (tag, options) in [("http", &[][..]), ("http-read", &["--read-only"])] {
        not_there_over_http(tag, options);
    }
}

fn not_there_over_http(tag: &str, options: &[&str]) {
    let home = Home::new(tag, &format!("{LOT}{ON}"));
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = free.local_addr().unwrap().port();
    drop(free);
    let mut server = home
        .command()
        .args(["mcp", "--transport", "http", "--port", &port.to_string()])
        .args(options)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let post = |body: Value, session: &str| -> String {
        let body = body.to_string();
        let mut stream = (0..200)
            .find_map(|_| {
                std::thread::sleep(std::time::Duration::from_millis(25));
                std::net::TcpStream::connect(("127.0.0.1", port)).ok()
            })
            .expect("the server listens");
        let head = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\nMCP-Protocol-Version: 2025-06-18\r\n{session}\
             Connection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(head.as_bytes()).unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    };
    let request = |id: u32, method: &str, params: Value| json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
    let client = json!({ "name": "test", "version": "0" });
    let hello = post(
        request(
            1,
            "initialize",
            json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": client }),
        ),
        "",
    );
    let session = hello
        .lines()
        .find(|line| line.to_lowercase().starts_with("mcp-session-id"))
        .map(|line| format!("{line}\r\n"))
        .expect("a session");
    post(
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        &session,
    );
    let listed = post(request(2, "tools/list", json!({})), &session);
    assert!(listed.contains("get_paper_positions"), "{listed}");
    lacks(&listed, &["get_real_"]);
    let call = json!({ "name": "get_real_holdings", "arguments": {} });
    let refused = post(request(3, "tools/call", call), &session);
    assert!(refused.contains("-32601"), "{refused}");
    lacks(&refused, &SHARES);
    server.kill().unwrap();
    server.wait().unwrap();
}

#[test]
fn connect_neither_switches_it_on_nor_speaks_of_it() {
    let home = Home::new("connect", LOT);
    let before = std::fs::read(home.own()).unwrap();
    for options in [
        &["cursor"][..],
        &["cursor", "--read-only"],
        &["goose"],
        &["--help"],
    ] {
        let connect = home.command().arg("connect").args(options).output();
        let out = connect.unwrap();
        assert!(out.status.success(), "{out:?}");
        let said = format!("{out:?}");
        lacks(
            &said,
            &["ai_apps", "real_holdings", "get_real_", "real shares"],
        );
    }
    assert_eq!(std::fs::read(home.own()).unwrap(), before);
    let entry = std::fs::read_to_string(home.0.join(".cursor/mcp.json")).unwrap();
    lacks(&entry, &["real_holdings", "get_real_", "ai_apps"]);
}
