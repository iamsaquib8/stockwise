//! The switch for the user's real shares with the real program, on every system: `mcp_real_holdings.rs` has the
//! rest and runs on Unix only. The settings folder is set, so that no real one is read.

mod offline;

use offline::offline;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const ON: &str = "[ai_apps]\nreal_holdings = true\n";

struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The names of the tools, and the answer to a question about the real trades of a share.
fn ask(data: &Path, work: &Path, options: &[&str]) -> (Vec<String>, Value) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
    let mut server = offline(&mut command)
        .arg("mcp")
        .args(options)
        .current_dir(work)
        .env("STOCKWISE_DATA_DIR", data)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = server.stdin.take().unwrap();
    let mut lines = BufReader::new(server.stdout.take().unwrap()).lines();
    let mut ask = |method: &str, params: Value| -> Value {
        let request = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        writeln!(input, "{request}").unwrap();
        serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap()
    };
    let client = json!({ "name": "test", "version": "0" });
    ask(
        "initialize",
        json!({ "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": client }),
    );
    let tools = ask("tools/list", json!({}))["result"]["tools"].take();
    let tools = tools.as_array().unwrap().iter();
    let tools = tools.map(|tool| tool["name"].as_str().unwrap().to_string());
    let tools = tools.collect();
    let trades = json!({ "name": "get_real_trades", "arguments": { "symbol": "TCS.NS" } });
    let answer = ask("tools/call", trades);
    drop(input);
    server.wait().unwrap();
    (tools, answer)
}

#[test]
fn only_a_line_in_the_users_own_settings_shows_the_tools() {
    let home = std::env::temp_dir().join(format!("stockwise-real-switch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let home = Home(home);
    let (data, work) = (home.0.join("data"), home.0.join("work"));
    std::fs::create_dir_all(data.join("holdings")).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let trades = json!({ "format": 1, "broker": "groww", "trades": [{
        "id": "ORDER-77001122", "date": "2025-01-01", "time": null, "side": "buy",
        "isin": "INE000A00000", "symbol": "TCS.NS", "name": "MADE UP LIMITED", "exchange": "NSE",
        "quantity": "4711", "price": "100", "value": "471100", "currency": "INR", "charges": "0",
    }]});
    std::fs::write(data.join("holdings/groww-trades.json"), trades.to_string()).unwrap();
    let own = data.join("config.toml");
    let real = |tools: &[String]| {
        tools
            .iter()
            .filter(|name| name.starts_with("get_real_"))
            .count()
    };

    let hidden = |what: &str, options: &[&str]| {
        let (tools, answer) = ask(&data, &work, options);
        assert_eq!(real(&tools), 0, "{what}: {tools:?}");
        assert!(tools.contains(&"get_paper_positions".to_string()), "{what}");
        assert!(!answer.to_string().contains("4711"), "{what}: {answer}");
    };
    hidden("without a settings file", &[]);
    std::fs::write(&own, "").unwrap();
    hidden("without the line", &[]);
    hidden("for reading only, without the line", &["--read-only"]);
    std::fs::write(&own, ON).unwrap();
    let order = "place_paper_order".to_string();
    // It is about what an app can change, not about what it can see.
    let (tools, only_reads) = ask(&data, &work, &["--read-only"]);
    assert_eq!(real(&tools), 3, "{tools:?}");
    assert!(!tools.contains(&order), "{tools:?}");

    let (tools, answer) = ask(&data, &work, &[]);
    assert!(tools.contains(&order), "{tools:?}");
    assert_eq!(answer, only_reads);
    assert_eq!(real(&tools), 3, "{tools:?}");
    let said = answer.to_string();
    assert!(said.contains("4711"), "{said}");
    for never in ["77001122", "INE000A00000", "MADE UP", "groww"] {
        assert!(!said.contains(never), "{never}: {said}");
    }

    // A file of a project may come from somebody else.
    std::fs::write(&own, "").unwrap();
    std::fs::write(work.join("stockwise.toml"), ON).unwrap();
    hidden("with the line in the file of a project", &[]);
    hidden("the same for reading only", &["--read-only"]);
}
