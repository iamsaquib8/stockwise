//! An AI app's server uses the settings file of the project it was connected from, as it is now.
#![cfg(unix)]

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};

fn stockwise(home: &Path, folder: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
    command.current_dir(folder).env("HOME", home);
    for name in [
        "STOCKWISE_DATA_DIR",
        "XDG_DATA_HOME",
        "XDG_CONFIG_HOME",
        "CODEX_HOME",
        "APPDATA",
    ] {
        command.env_remove(name);
    }
    command
}

/// `connect --read-only` registers a server without order tools, also when the settings turn on orders for
/// the practice account.
#[test]
fn an_app_connected_for_reading_only_has_no_order_tools() {
    let home = std::env::temp_dir().join(format!("stockwise-mcp-read-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let home = home.canonicalize().unwrap();
    let settings = home.join("stockwise.toml");
    std::fs::write(&settings, "[practice_orders]\nalpaca = true\n").unwrap();
    let connect = |options: &[&str]| -> Vec<String> {
        let connect = [&["connect", "cursor"], options].concat();
        let out = stockwise(&home, &home).args(connect).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let entry = std::fs::read_to_string(home.join(".cursor/mcp.json")).unwrap();
        let entry: Value = serde_json::from_str(&entry).unwrap();
        serde_json::from_value(entry["mcpServers"]["stockwise"]["args"].clone()).unwrap()
    };
    let tools = |args: Vec<String>| -> String {
        let mut server = stockwise(&home, &home)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = server.stdin.take().unwrap();
        let mut lines = BufReader::new(server.stdout.take().unwrap()).lines();
        let client = json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "test", "version": "0" },
        });
        let mut last = String::new();
        for (method, params) in [("initialize", client), ("tools/list", json!({}))] {
            let request = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
            writeln!(input, "{request}").unwrap();
            last = lines.next().unwrap().unwrap();
            if method == "initialize" {
                let ready = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
                writeln!(input, "{ready}").unwrap();
            }
        }
        drop(input);
        server.wait().unwrap();
        last
    };
    let read_only = connect(&["--read-only"]);
    assert_eq!(read_only[..2], ["mcp", "--read-only"]);
    let offered = tools(read_only);
    assert!(offered.contains("get_paper_positions"), "{offered}");
    for hidden in ["place_paper_order", "cancel_paper_order", "practice_order"] {
        assert!(!offered.contains(hidden), "{hidden}: {offered}");
    }
    // Connecting again without the option gives the tools back.
    let usual = connect(&[]);
    assert!(!usual.contains(&"--read-only".to_string()), "{usual:?}");
    let offered = tools(usual);
    assert!(offered.contains("place_paper_order") && offered.contains("stage_practice_order"));

    for wrong in [
        &["connect", "--read-only"][..],
        &["connect", "--list", "--read-only"],
    ] {
        let out = stockwise(&home, &home).args(wrong).output().unwrap();
        assert!(!out.status.success(), "{wrong:?}");
    }
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn a_connected_server_follows_the_settings_file_of_the_project() {
    let home = std::env::temp_dir().join(format!("stockwise-mcp-cfg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let project = home.join("my trades");
    std::fs::create_dir_all(&project).unwrap();
    let home = home.canonicalize().unwrap();
    let project = home.join("my trades");
    let settings = project.join("stockwise.toml");
    std::fs::write(&settings, "[risk]\nkill_switch_armed = true\n").unwrap();

    let out = stockwise(&home, &project)
        .args(["connect", "cursor"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let entry = std::fs::read_to_string(home.join(".cursor/mcp.json")).unwrap();
    let entry: Value = serde_json::from_str(&entry).unwrap();
    let args = &entry["mcpServers"]["stockwise"]["args"];
    assert_eq!(
        *args,
        json!(["mcp", "--config", settings.to_str().unwrap()])
    );

    // Start it as the AI app would: the registered arguments, in another folder.
    let args = args.as_array().unwrap().iter().map(|a| a.as_str().unwrap());
    let mut server = stockwise(&home, &home)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = server.stdin.take().unwrap();
    let mut lines = BufReader::new(server.stdout.take().unwrap()).lines();
    let mut ask = |id: u32, method: &str, params: Value| -> Value {
        let request = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(input, "{request}").unwrap();
        let answer = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
        if id == 0 {
            let ready = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
            writeln!(input, "{ready}").unwrap();
        }
        answer
    };
    let client = json!({
        "protocolVersion": "2025-06-18",
        "capabilities": {},
        "clientInfo": { "name": "test", "version": "0" },
    });
    ask(0, "initialize", client);
    let mut state = |id| -> Value {
        let answer = ask(
            id,
            "resources/read",
            json!({ "uri": "stockwise://risk/state" }),
        );
        let text = answer["result"]["contents"][0]["text"].as_str().unwrap();
        serde_json::from_str(text).unwrap()
    };
    assert_eq!(state(1)["limits"]["kill_switch_armed"], true);
    std::fs::write(&settings, "[risk]\nkill_switch_armed = false\n").unwrap();
    assert_eq!(
        state(2)["limits"]["kill_switch_armed"],
        true,
        "not settled yet"
    );
    let earlier = std::time::SystemTime::now() - std::time::Duration::from_secs(2);
    let file = std::fs::File::options().write(true).open(&settings);
    file.unwrap().set_modified(earlier).unwrap();
    assert_eq!(state(3)["limits"]["kill_switch_armed"], false);
    std::fs::write(&settings, "[risk\n").unwrap();
    let broken = state(4);
    assert!(broken["limits"].is_null(), "{broken}");
    assert!(broken["error"].as_str().unwrap().contains("stockwise.toml"));
    server.kill().unwrap();
    server.wait().unwrap();
    std::fs::remove_dir_all(&home).unwrap();
}
