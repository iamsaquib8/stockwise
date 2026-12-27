//! Multi-host MCP configuration installer (`stockwise connect`) covering 14 AI hosts.

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use stockwise_types::folders;

/// Embedded core agent skill installed into AI hosts that support `SKILL.md` directories.
pub const SKILL: &str = include_str!("../skills/stockwise/SKILL.md");

/// Every embedded skill as (directory name, text), the core one first.
pub const SKILLS: [(&str, &str); 4] = [
    ("stockwise", SKILL),
    (
        "stockwise-research",
        include_str!("../skills/stockwise-research/SKILL.md"),
    ),
    (
        "stockwise-testing",
        include_str!("../skills/stockwise-testing/SKILL.md"),
    ),
    (
        "stockwise-paper-trading",
        include_str!("../skills/stockwise-paper-trading/SKILL.md"),
    ),
];

/// Canonical identifiers for all 14 supported AI hosts, matching [`clients`] ordering.
pub const CLIENT_IDS: &[&str] = &[
    "claude-desktop",
    "claude-code",
    "cursor",
    "windsurf",
    "vscode",
    "cline",
    "gemini-cli",
    "antigravity",
    "codex",
    "zed",
    "lm-studio",
    "opencode",
    "goose",
    "continue",
];

/// The option of `stockwise mcp` and `stockwise connect` for an app that only reads.
const READ_ONLY: &str = "--read-only";

/// Configuration file format expected by an AI host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// `{"mcpServers": {"stockwise": {"command", "args"}}}`.
    McpServers,
    /// `{"servers": {"stockwise": {"type": "stdio", "command", "args"}}}`.
    VsCode,
    /// `{"context_servers": {"stockwise": {"command", "args"}}}`.
    Zed,
    /// `{"mcp": {"stockwise": {"type": "local", "command": [..], "enabled": true}}}`.
    OpenCode,
    /// `[mcp_servers.stockwise]` table in TOML.
    CodexToml,
    /// Managed via the `claude mcp add` CLI.
    ClaudeCli,
    /// Manual snippet installation.
    Manual,
}

/// Descriptor for a supported MCP host.
#[derive(Debug, Clone)]
pub struct Client {
    /// Stable CLI identifier from [`CLIENT_IDS`].
    pub id: &'static str,
    /// Human-readable host name.
    pub name: &'static str,
    /// Config schema format.
    pub format: Format,
    /// Candidate config paths (first existing wins; first is created when none exist).
    pub paths: Vec<PathBuf>,
    /// Directory whose presence indicates the host is installed.
    pub marker: Option<PathBuf>,
    /// Skills root directory (`<dir>/<skill>/SKILL.md`), if supported.
    pub skills: Option<PathBuf>,
    /// Manual setup hint for [`Format::Manual`] hosts.
    pub hint: &'static str,
}

/// Result report returned by [`register_client`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConnectReport {
    /// Host identifier.
    pub client: String,
    /// Registration status (`"connected"`, `"manual"`).
    pub status: String,
    /// Config file updated, if any.
    pub config_path: Option<PathBuf>,
    /// Backup file created before overwriting an existing config, if any.
    pub backup_path: Option<PathBuf>,
    /// Installed core `SKILL.md` path, if skills were written.
    pub skill_path: Option<PathBuf>,
    /// Human-readable detail or manual instruction snippet.
    pub detail: String,
}

fn abs_env_dir(name: &str) -> Option<PathBuf> {
    let raw = std::env::var_os(name)?;
    if raw.is_empty() {
        return None;
    }
    let path = PathBuf::from(raw);
    path.is_absolute().then_some(path)
}

/// Enumerate all 14 supported MCP hosts rooted under `home`, honoring standard
/// `CODEX_HOME`, `XDG_CONFIG_HOME`, and `APPDATA` overrides when set to non-empty absolute paths.
#[must_use]
pub fn clients(home: &Path) -> Vec<Client> {
    let appdata = abs_env_dir("APPDATA");
    let xdg = abs_env_dir("XDG_CONFIG_HOME");
    let codex_home = abs_env_dir("CODEX_HOME");
    clients_with_overrides(
        home,
        codex_home.as_deref(),
        xdg.as_deref(),
        appdata.as_deref(),
    )
}

fn non_empty_abs(path: Option<&Path>) -> Option<&Path> {
    path.filter(|p| !p.as_os_str().is_empty() && p.is_absolute())
}

fn clients_with_overrides(
    home: &Path,
    codex_home: Option<&Path>,
    xdg_override: Option<&Path>,
    appdata_override: Option<&Path>,
) -> Vec<Client> {
    let mac = cfg!(target_os = "macos");
    let win = cfg!(windows);
    let app_support = home.join("Library").join("Application Support");
    let appdata = non_empty_abs(appdata_override)
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join("AppData").join("Roaming"));
    let xdg = non_empty_abs(xdg_override)
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    let app = |name: &str| {
        if mac {
            app_support.join(name)
        } else if win {
            appdata.join(name)
        } else {
            xdg.join(name)
        }
    };
    let code_user = app("Code").join("User");
    let codex_dir = non_empty_abs(codex_home)
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".codex"));
    vec![
        Client {
            id: "claude-desktop",
            name: "Claude Desktop",
            format: Format::McpServers,
            paths: vec![app("Claude").join("claude_desktop_config.json")],
            marker: Some(app("Claude")),
            skills: None,
            hint: "",
        },
        Client {
            id: "claude-code",
            name: "Claude Code",
            format: Format::ClaudeCli,
            paths: vec![],
            marker: Some(home.join(".claude")),
            skills: Some(home.join(".claude").join("skills")),
            hint: "",
        },
        Client {
            id: "cursor",
            name: "Cursor",
            format: Format::McpServers,
            paths: vec![home.join(".cursor").join("mcp.json")],
            marker: Some(home.join(".cursor")),
            skills: None,
            hint: "",
        },
        Client {
            id: "windsurf",
            name: "Windsurf",
            format: Format::McpServers,
            paths: vec![
                home.join(".codeium")
                    .join("windsurf")
                    .join("mcp_config.json"),
            ],
            marker: Some(home.join(".codeium").join("windsurf")),
            skills: None,
            hint: "",
        },
        Client {
            id: "vscode",
            name: "VS Code (Copilot agent mode)",
            format: Format::VsCode,
            paths: vec![code_user.join("mcp.json")],
            marker: Some(code_user.clone()),
            skills: None,
            hint: "",
        },
        Client {
            id: "cline",
            name: "Cline (VS Code)",
            format: Format::McpServers,
            paths: vec![
                code_user
                    .join("globalStorage")
                    .join("saoudrizwan.claude-dev")
                    .join("settings")
                    .join("cline_mcp_settings.json"),
            ],
            marker: Some(
                code_user
                    .join("globalStorage")
                    .join("saoudrizwan.claude-dev"),
            ),
            skills: None,
            hint: "",
        },
        Client {
            id: "gemini-cli",
            name: "Gemini CLI",
            format: Format::McpServers,
            paths: vec![home.join(".gemini").join("settings.json")],
            marker: Some(home.join(".gemini")),
            skills: None,
            hint: "",
        },
        Client {
            id: "antigravity",
            name: "Google Antigravity",
            format: Format::McpServers,
            paths: vec![
                home.join(".gemini")
                    .join("antigravity")
                    .join("mcp_config.json"),
                home.join(".gemini").join("config").join("mcp_config.json"),
            ],
            marker: Some(home.join(".gemini").join("antigravity")),
            skills: Some(home.join(".gemini").join("antigravity").join("skills")),
            hint: "",
        },
        Client {
            id: "codex",
            name: "OpenAI Codex CLI",
            format: Format::CodexToml,
            paths: vec![codex_dir.join("config.toml")],
            marker: Some(codex_dir),
            skills: None,
            hint: "",
        },
        Client {
            id: "zed",
            name: "Zed",
            format: Format::Zed,
            paths: vec![if win {
                appdata.join("Zed").join("settings.json")
            } else {
                xdg.join("zed").join("settings.json")
            }],
            marker: Some(if win {
                appdata.join("Zed")
            } else {
                xdg.join("zed")
            }),
            skills: None,
            hint: "",
        },
        Client {
            id: "lm-studio",
            name: "LM Studio",
            format: Format::McpServers,
            paths: vec![home.join(".lmstudio").join("mcp.json")],
            marker: Some(home.join(".lmstudio")),
            skills: None,
            hint: "",
        },
        Client {
            id: "opencode",
            name: "opencode",
            format: Format::OpenCode,
            paths: vec![xdg.join("opencode").join("opencode.json")],
            marker: Some(xdg.join("opencode")),
            skills: None,
            hint: "",
        },
        Client {
            id: "goose",
            name: "Goose",
            format: Format::Manual,
            paths: vec![],
            marker: None,
            skills: None,
            hint: "run `goose configure`, Add Extension, Command-line Extension, with the command",
        },
        Client {
            id: "continue",
            name: "Continue",
            format: Format::Manual,
            paths: vec![],
            marker: None,
            skills: None,
            hint: "add an entry named stockwise under mcpServers in ~/.continue/config.yaml, with the command",
        },
    ]
}

/// Returns `true` if `client`'s marker directory or any candidate config file exists.
#[must_use]
pub fn detected(client: &Client) -> bool {
    client.marker.as_ref().is_some_and(|p| p.exists()) || client.paths.iter().any(|p| p.exists())
}

fn servers_key(format: Format) -> &'static str {
    match format {
        Format::VsCode => "servers",
        Format::Zed => "context_servers",
        Format::OpenCode => "mcp",
        _ => "mcpServers",
    }
}

fn entry_json(format: Format, command: &str, args: &[&str]) -> Value {
    match format {
        Format::VsCode => json!({"type": "stdio", "command": command, "args": args}),
        Format::OpenCode => {
            let mut cmd = vec![command.to_string()];
            cmd.extend(args.iter().map(|s| (*s).to_string()));
            json!({"type": "local", "command": cmd, "enabled": true})
        }
        _ => json!({"command": command, "args": args}),
    }
}

/// Merge (or remove) the `stockwise` MCP server entry in a JSON configuration string.
pub fn merge_json(
    text: &str,
    format: Format,
    command: &str,
    args: &[&str],
    remove: bool,
) -> Result<String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut root: Value = if text.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(text).with_context(|| {
            let mut why = "not plain JSON (comments or trailing commas?)".to_string();
            if !remove {
                let mut servers = Map::new();
                servers.insert("stockwise".into(), entry_json(format, command, args));
                let mut snippet = Map::new();
                snippet.insert(servers_key(format).into(), servers.into());
                why.push_str("; nothing was changed. Add this to it by hand:\n");
                why.push_str(&format!("{:#}", Value::from(snippet)));
            }
            why
        })?
    };
    let obj = root
        .as_object_mut()
        .context("the config file is not a JSON object")?;
    let key = servers_key(format);
    if remove {
        if let Some(servers) = obj.get_mut(key) {
            let servers = servers
                .as_object_mut()
                .with_context(|| format!("`{key}` is not a JSON object"))?;
            servers.remove("stockwise");
        }
        return Ok(serde_json::to_string_pretty(&root)? + "\n");
    }
    let servers = obj
        .entry(key.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let servers = servers
        .as_object_mut()
        .with_context(|| format!("`{key}` is not a JSON object"))?;
    servers.insert("stockwise".into(), entry_json(format, command, args));
    Ok(serde_json::to_string_pretty(&root)? + "\n")
}

/// Returns `true` when `line` (outside any multiline string) is a `[mcp_servers.stockwise]`
/// table header, accounting for surrounding whitespace, quoted key segments, and inline comments.
fn is_stockwise_table_header(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix('[') else {
        return false;
    };
    let Some((inner, tail)) = rest.split_once(']') else {
        return false;
    };
    let tail = tail.trim();
    if !tail.is_empty() && !tail.starts_with('#') {
        return false;
    }
    // Reject array-of-tables `[[...]]`.
    if inner.starts_with('[') {
        return false;
    }
    let parts: Vec<&str> = inner
        .split('.')
        .map(|seg| seg.trim().trim_matches('"').trim_matches('\''))
        .collect();
    parts == ["mcp_servers", "stockwise"]
}

/// Track TOML triple-quoted multiline string delimiters (`"""` or `'''`) across a line.
fn update_multiline_state(line: &str, in_delim: &mut Option<&'static str>) {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match *in_delim {
            Some(delim) => {
                if delim == "\"\"\""
                    && bytes[i] == b'\\'
                    && matches!(bytes.get(i + 1), Some(b'\\' | b'"'))
                {
                    i += 2;
                    continue;
                }
                if line[i..].starts_with(delim) {
                    *in_delim = None;
                    i += 3;
                    continue;
                }
                i += line[i..].chars().next().map_or(1, char::len_utf8);
            }
            None => {
                if bytes[i] == b'#' {
                    break;
                }
                if line[i..].starts_with("\"\"\"") {
                    *in_delim = Some("\"\"\"");
                    i += 3;
                    continue;
                }
                if line[i..].starts_with("'''") {
                    *in_delim = Some("'''");
                    i += 3;
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == b'\\' && matches!(bytes.get(i + 1), Some(b'\\' | b'"')) {
                            i += 2;
                            continue;
                        }
                        if bytes[i] == b'"' {
                            i += 1;
                            break;
                        }
                        i += line[i..].chars().next().map_or(1, char::len_utf8);
                    }
                    continue;
                }
                if bytes[i] == b'\'' {
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == b'\'' {
                            i += 1;
                            break;
                        }
                        i += line[i..].chars().next().map_or(1, char::len_utf8);
                    }
                    continue;
                }
                i += line[i..].chars().next().map_or(1, char::len_utf8);
            }
        }
    }
}

/// Format a string as a valid TOML basic string, escaping all TOML special and control
/// characters to prevent breakage and TOML injection.
fn toml_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\u{08}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{0C}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 || c == '\u{7F}' => {
                out.push_str(&format!("\\u{:04X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Merge (or remove) the `[mcp_servers.stockwise]` table in Codex's `config.toml`,
/// preserving unrelated tables, `[mcp_servers.stockwise.*]` subtables, and comments verbatim.
pub fn merge_toml(text: &str, command: &str, args: &[&str], remove: bool) -> Result<String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if !text.trim().is_empty() {
        toml::from_str::<toml::Table>(text)
            .context("existing Codex config.toml is not valid TOML")?;
    }
    let header = "[mcp_servers.stockwise]";
    let mut out = String::new();
    let mut skipping = false;
    let mut in_multiline: Option<&'static str> = None;
    for line in text.lines() {
        let was_multiline = in_multiline.is_some();
        let trimmed = line.trim();
        if !was_multiline && trimmed.starts_with('[') {
            skipping = is_stockwise_table_header(trimmed);
        }
        update_multiline_state(line, &mut in_multiline);
        if !skipping {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !remove {
        if !out.is_empty() && !out.ends_with("\n\n") {
            out.push('\n');
        }
        let escaped_args = args
            .iter()
            .map(|a| toml_string(a))
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!(
            "{header}\ncommand = {}\nargs = [{escaped_args}]\n",
            toml_string(command),
        ));
    }
    toml::from_str::<toml::Table>(&out)
        .context("merged Codex config.toml failed TOML validation (check for conflicting dotted or inline keys)")?;
    Ok(out)
}

/// Whether the settings of an AI host start StockWise for reading only. Settings that cannot be read say no.
fn reads_only(text: &str, format: Format) -> bool {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let (key, settings) = match format {
        Format::CodexToml => ("mcp_servers", toml::from_str(text).ok()),
        _ => (servers_key(format), serde_json::from_str(text).ok()),
    };
    let entry = settings
        .as_ref()
        .and_then(|settings: &Value| settings.get(key)?.get("stockwise"));
    // OpenCode has the program and its arguments in one list.
    ["args", "command"].iter().any(|list| {
        let words = entry.and_then(|entry| entry.get(list)?.as_array());
        words.is_some_and(|words| words.iter().any(|word| word == READ_ONLY))
    })
}

/// The settings file in which Claude Code keeps what `claude mcp add --scope user` adds.
fn claude_code_settings(client: &Client) -> Option<PathBuf> {
    let home = || client.marker.as_deref()?.parent().map(Path::to_path_buf);
    let folder = abs_env_dir("CLAUDE_CONFIG_DIR").or_else(home)?;
    Some(folder.join(".claude.json"))
}

fn write_file_atomic(target: &Path, content: &str) -> Result<()> {
    use std::io::Write;
    let parent = target
        .parent()
        .with_context(|| format!("target path {} has no parent directory", target.display()))?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("cannot create directory {}", parent.display()))?;
    let existing_mode = std::fs::metadata(target).ok().map(|m| m.permissions());
    let unique = format!(
        ".{}.stockwise-{}.tmp",
        target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config"),
        std::process::id()
    );
    let tmp = parent.join(unique);
    // Host configs can hold API keys, so the copy must never be readable by others.
    let mut file = stockwise_types::private_fs::create_new(&tmp)
        .with_context(|| format!("cannot create temp file {}", tmp.display()))?;
    if let Err(e) = file
        .write_all(content.as_bytes())
        .and_then(|()| file.sync_all())
    {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("cannot write temp file {}", tmp.display()));
    }
    drop(file);
    if let Some(perms) = existing_mode {
        let _ = std::fs::set_permissions(&tmp, perms);
    }
    if let Err(e) = std::fs::rename(&tmp, target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("cannot replace config {}", target.display()));
    }
    Ok(())
}

fn select_config_path(client: &Client) -> Result<&Path> {
    if let Some(existing) = client.paths.iter().find(|p| p.exists() || p.is_symlink()) {
        return Ok(existing.as_path());
    }
    client
        .paths
        .first()
        .map(PathBuf::as_path)
        .with_context(|| format!("client `{}` has no configured path", client.id))
}

fn backup_path_for(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".stockwise.bak");
    PathBuf::from(os)
}

fn write_skill(skills_root: &Path) -> Result<PathBuf> {
    let path = |name: &str| skills_root.join(name).join("SKILL.md");
    // The core skill points to the others, so it goes last: a failure keeps the old one.
    for (name, text) in SKILLS.into_iter().rev() {
        write_file_atomic(&path(name), text)?;
    }
    Ok(path(SKILLS[0].0))
}

/// Run `claude mcp add`. It refuses a name that is there, so an earlier entry is removed first: it may
/// name another settings file or folder.
fn add_to_claude_code(command: &str, args: &[&str]) -> Result<()> {
    let claude = |args: &[&str]| {
        let out = std::process::Command::new("claude")
            .args(args)
            .output()
            .context("cannot execute `claude` CLI")?;
        let said = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Ok::<_, anyhow::Error>((out.status, said))
    };
    let mut add = vec!["mcp", "add", "--scope", "user", "stockwise", "--", command];
    add.extend(args);
    let (mut status, mut said) = claude(&add)?;
    let mut removed = "";
    if !status.success() && said.contains("already exists") {
        (status, said) = claude(&["mcp", "remove", "--scope", "user", "stockwise"])?;
        if !status.success() {
            bail!("`claude mcp remove` exited with {status}: {said}");
        }
        removed = ". The earlier entry is removed; run `connect` again";
        (status, said) = claude(&add)?;
    }
    if !status.success() {
        bail!("`claude mcp add` exited with {status}: {said}{removed}");
    }
    Ok(())
}

/// Register the `stockwise` MCP server (and its skills, where supported) for `client`.
///
/// `config` is the settings file the server is to read. An AI host starts the server in a folder of
/// its own, where it would not find one next to the user's project. `data_dir` is the one folder for
/// everything, if the user has set one: the host does not pass on the environment of the user's shell.
/// With `read_only` the server offers no tool that changes the paper account or prepares an order.
pub fn register_client(
    client: &Client,
    bin_path: &Path,
    config: Option<&Path>,
    data_dir: Option<&Path>,
    read_only: bool,
) -> Result<ConnectReport> {
    let command = bin_path
        .to_str()
        .with_context(|| format!("binary path is not valid UTF-8: {}", bin_path.display()))?
        .to_string();
    let mut args = vec!["mcp"];
    if read_only {
        args.push(READ_ONLY);
    }
    if let Some(config) = config {
        let path = config
            .to_str()
            .with_context(|| format!("settings path is not valid UTF-8: {}", config.display()))?;
        args.extend(["--config", path]);
    }
    if let Some(folder) = data_dir {
        let path = folder
            .to_str()
            .with_context(|| format!("folder is not valid UTF-8: {}", folder.display()))?;
        args.extend([folders::OPTION, path]);
    }
    let shown = std::iter::once(command.as_str())
        .chain(args.iter().copied())
        .map(|part| {
            if part.contains(char::is_whitespace) {
                format!("\"{part}\"")
            } else {
                part.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    let settings = if config.is_some() {
        ""
    } else {
        " (no settings file found, so it uses the default risk limits)"
    };

    // Somebody who connects again, for example after an update, may have forgotten the option.
    let all_tools_again = |earlier: &str| {
        if read_only || !reads_only(earlier, client.format) {
            return String::new();
        }
        format!(
            ". Until now this app could only read. From now on it can change your paper account. To let it only read \
             again, run `stockwise connect {} {READ_ONLY}`",
            client.id
        )
    };

    // The app is connected by then, so an error here has to say what it can do from now on.
    let add_skills = |all_tools: &str| {
        let added = client.skills.as_deref().map(write_skill).transpose();
        added.with_context(|| {
            format!("the app is connected, but its skills could not be installed{all_tools}")
        })
    };

    if client.format == Format::Manual {
        return Ok(ConnectReport {
            client: client.id.to_string(),
            status: "manual".into(),
            config_path: None,
            backup_path: None,
            skill_path: None,
            detail: format!("{}: {shown}{settings}", client.hint),
        });
    }

    if client.format == Format::ClaudeCli {
        let earlier = claude_code_settings(client)
            .and_then(|path| std::fs::read_to_string(path).ok())
            .unwrap_or_default();
        add_to_claude_code(&command, &args)?;
        let skill_path = add_skills(&all_tools_again(&earlier))?;
        return Ok(ConnectReport {
            client: client.id.to_string(),
            status: "connected".into(),
            config_path: None,
            backup_path: None,
            skill_path,
            detail: format!(
                "registered via `claude mcp add`: {shown}{settings}{}",
                all_tools_again(&earlier)
            ),
        });
    }

    let cfg_path = select_config_path(client)?.to_path_buf();
    let write_target = if cfg_path.is_symlink() {
        std::fs::canonicalize(&cfg_path)
            .with_context(|| format!("broken symlink config path {}", cfg_path.display()))?
    } else {
        cfg_path.clone()
    };

    let existed = match std::fs::symlink_metadata(&write_target) {
        Ok(meta) => {
            if !meta.file_type().is_file() {
                bail!(
                    "config target {} is not a regular file",
                    write_target.display()
                );
            }
            true
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            return Err(e)
                .with_context(|| format!("cannot stat config {}", write_target.display()));
        }
    };
    let existing = if existed {
        std::fs::read_to_string(&write_target)
            .with_context(|| format!("cannot read config {}", write_target.display()))?
    } else {
        String::new()
    };

    let updated = match client.format {
        Format::CodexToml => merge_toml(&existing, &command, &args, false)?,
        fmt => merge_json(&existing, fmt, &command, &args, false)
            .with_context(|| format!("cannot change {}", write_target.display()))?,
    };

    let mut backup_path = None;
    if updated != existing {
        if existed {
            let bak = backup_path_for(&write_target);
            if std::fs::symlink_metadata(&bak).is_ok_and(|m| m.file_type().is_symlink()) {
                bail!("refusing to overwrite symlink backup {}", bak.display());
            }
            std::fs::copy(&write_target, &bak)
                .with_context(|| format!("cannot write backup {}", bak.display()))?;
            backup_path = Some(bak);
        }
        write_file_atomic(&write_target, &updated)?;
    }

    let skill_path = add_skills(&all_tools_again(&existing))?;

    Ok(ConnectReport {
        client: client.id.to_string(),
        status: "connected".into(),
        config_path: Some(cfg_path),
        backup_path,
        skill_path,
        detail: format!(
            "registered `{shown}`{settings}{}",
            all_tools_again(&existing)
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempHome(PathBuf);

    impl TempHome {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "stockwise-mcp-connect-{tag}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn client_ids_lists_all_fourteen_hosts() {
        assert_eq!(CLIENT_IDS.len(), 14);
        let tmp = TempHome::new("ids");
        let list = clients_with_overrides(&tmp.0, None, None, None);
        let ids: Vec<&str> = list.iter().map(|c| c.id).collect();
        assert_eq!(ids.as_slice(), CLIENT_IDS);
    }

    #[test]
    fn embedded_skills_are_named_synced_and_without_removed_features() {
        for (name, text) in SKILLS {
            assert!(
                text.starts_with(&format!("---\nname: {name}\ndescription: ")),
                "{name}: bad frontmatter"
            );
            let lower = text.to_ascii_lowercase();
            for forbidden in ["tax", "rsu", "capital-gains", "mutual fund", "sip"] {
                assert!(
                    !lower.contains(forbidden),
                    "{name} must not reference `{forbidden}`"
                );
            }
            assert!(
                lower.contains("never invent buy/sell calls"),
                "{name}: safety rule missing"
            );
            // Keep the repo-root copy in sync with the embedded one.
            let repo =
                Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../../skills/{name}/SKILL.md"));
            assert_eq!(
                std::fs::read_to_string(&repo).unwrap(),
                text,
                "skills/{name}/SKILL.md drifted from the embedded copy"
            );
        }
        assert!(SKILL.contains("stockwise-vault"));
        assert!(SKILL.contains("stockwise.toml"));
        for (name, _) in &SKILLS[1..] {
            assert!(SKILL.contains(&format!("`{name}`")), "core omits {name}");
        }
    }

    #[test]
    fn installs_every_skill_and_leaves_other_skills_alone() {
        let tmp = TempHome::new("skills");
        let root = tmp.0.join("skills");
        let other = root.join("someone-else").join("SKILL.md");
        std::fs::create_dir_all(other.parent().unwrap()).unwrap();
        std::fs::write(&other, "not ours").unwrap();
        std::fs::create_dir_all(root.join("stockwise")).unwrap();
        std::fs::write(root.join("stockwise").join("SKILL.md"), "old big skill").unwrap();

        for _ in 0..2 {
            let core = write_skill(&root).unwrap();
            assert_eq!(core, root.join("stockwise").join("SKILL.md"));
        }
        for (name, text) in SKILLS {
            let installed = std::fs::read_to_string(root.join(name).join("SKILL.md")).unwrap();
            assert_eq!(installed, text, "{name}");
        }
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "not ours");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), SKILLS.len() + 1);

        // One skill cannot be written: the old core stays.
        let blocked = tmp.0.join("blocked");
        std::fs::create_dir_all(blocked.join("stockwise")).unwrap();
        std::fs::write(blocked.join("stockwise").join("SKILL.md"), "old big skill").unwrap();
        std::fs::write(blocked.join("stockwise-research"), "a file in the way").unwrap();
        assert!(write_skill(&blocked).is_err());
        let core = std::fs::read_to_string(blocked.join("stockwise").join("SKILL.md")).unwrap();
        assert_eq!(core, "old big skill");
    }

    #[test]
    fn merge_json_formats_and_comment_rejection() {
        let vs: Value = serde_json::from_str(
            &merge_json("", Format::VsCode, "/bin/sw", &["mcp"], false).unwrap(),
        )
        .unwrap();
        assert_eq!(vs["servers"]["stockwise"]["type"], "stdio");

        let zed: Value = serde_json::from_str(
            &merge_json("{}", Format::Zed, "/bin/sw", &["mcp"], false).unwrap(),
        )
        .unwrap();
        assert!(zed["context_servers"]["stockwise"].is_object());

        let oc: Value = serde_json::from_str(
            &merge_json("", Format::OpenCode, "/bin/sw", &["mcp"], false).unwrap(),
        )
        .unwrap();
        assert_eq!(oc["mcp"]["stockwise"]["command"][1], "mcp");

        // What cannot be merged is shown to paste, in the form this app reads.
        for (format, key) in [
            (Format::Zed, "context_servers"),
            (Format::VsCode, "servers"),
        ] {
            let err = merge_json("{ // comment\n }", format, "/bin/sw", &["mcp"], false);
            let err = err.unwrap_err().to_string();
            let snippet: Value = serde_json::from_str(&err[err.find('{').unwrap()..]).unwrap();
            assert_eq!(snippet[key]["stockwise"]["command"], "/bin/sw", "{err}");
            assert_eq!(snippet[key]["stockwise"]["args"][0], "mcp", "{err}");
        }
    }

    #[test]
    fn registers_claude_desktop_cursor_antigravity_and_codex_in_temp_home() {
        let tmp = TempHome::new("register");
        let bin = Path::new("/usr/local/bin/stockwise");
        let list = clients_with_overrides(&tmp.0, None, None, None);

        for id in ["claude-desktop", "cursor", "antigravity"] {
            let c = list.iter().find(|c| c.id == id).unwrap();
            let report = register_client(c, bin, None, None, false).unwrap();
            assert_eq!(report.client, id);
            assert_eq!(report.status, "connected");
            let cfg_path = report.config_path.expect("config path");
            let doc: Value =
                serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
            assert_eq!(
                doc["mcpServers"]["stockwise"]["command"],
                "/usr/local/bin/stockwise"
            );
            assert_eq!(doc["mcpServers"]["stockwise"]["args"][0], "mcp");
            if id == "antigravity" {
                let skill_path = report.skill_path.expect("antigravity skill path");
                assert!(
                    std::fs::read_to_string(skill_path)
                        .unwrap()
                        .contains("stockwise-vault")
                );
            }
        }

        // Pre-populate Codex config.toml to verify non-destructive merge + backup creation.
        let codex = list.iter().find(|c| c.id == "codex").unwrap();
        let codex_path = &codex.paths[0];
        std::fs::create_dir_all(codex_path.parent().unwrap()).unwrap();
        std::fs::write(
            codex_path,
            "model = \"o4\"\n\n[mcp_servers.github]\ncommand = \"gh\"\n",
        )
        .unwrap();
        let report = register_client(codex, bin, None, None, false).unwrap();
        assert_eq!(report.status, "connected");
        assert!(report.backup_path.expect("backup path").exists());
        let text = std::fs::read_to_string(codex_path).unwrap();
        assert!(text.contains("[mcp_servers.github]"));
        let parsed: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(
            parsed["mcp_servers"]["stockwise"]["command"].as_str(),
            Some("/usr/local/bin/stockwise")
        );

        // Idempotent second run produces no duplicate table.
        let second = register_client(codex, bin, None, None, false).unwrap();
        assert_eq!(second.backup_path, None);
        let text2 = std::fs::read_to_string(codex_path).unwrap();
        assert_eq!(text2, text);

        // For reading only, and back.
        for (read_only, wanted) in [(true, vec!["mcp", "--read-only"]), (false, vec!["mcp"])] {
            register_client(codex, bin, None, None, read_only).unwrap();
            let text = std::fs::read_to_string(codex_path).unwrap();
            let parsed: toml::Table = toml::from_str(&text).unwrap();
            let args = parsed["mcp_servers"]["stockwise"]["args"].as_array();
            let args: Vec<&str> = args.unwrap().iter().filter_map(|a| a.as_str()).collect();
            assert_eq!(args, wanted);
        }

        // Manual host prints snippet.
        let goose = list.iter().find(|c| c.id == "goose").unwrap();
        let goose_report = register_client(goose, bin, None, None, false).unwrap();
        assert_eq!(goose_report.status, "manual");
        assert!(goose_report.detail.contains("/usr/local/bin/stockwise mcp"));
    }

    #[test]
    fn connecting_without_the_option_says_that_the_app_can_do_more_again() {
        let home = TempHome::new("again");
        let bin = Path::new("/usr/local/bin/stockwise");
        let list = clients_with_overrides(&home.0, None, None, None);
        let by_file = list
            .iter()
            .filter(|c| !matches!(c.format, Format::Manual | Format::ClaudeCli));
        for client in by_file {
            let connect = |read_only| {
                let report = register_client(client, bin, None, None, read_only).unwrap();
                report.detail.contains("Until now this app could only read")
                    && report
                        .detail
                        .contains(&format!("`stockwise connect {} --read-only`", client.id))
            };
            // New, for reading only, the same again, everything, and the same again.
            let said = [false, true, true, false, false].map(connect);
            assert_eq!(said, [false, false, false, true, false], "{}", client.id);
        }
    }

    /// The entry is there by then, so the next try cannot say it any more.
    #[test]
    fn a_failure_with_the_skills_does_not_hide_that_the_app_can_do_more() {
        let home = TempHome::new("skills-fail");
        let bin = Path::new("/usr/local/bin/stockwise");
        let list = clients_with_overrides(&home.0, None, None, None);
        let client = list.iter().find(|c| c.id == "antigravity").unwrap();
        register_client(client, bin, None, None, true).unwrap();
        let skills = client.skills.as_deref().unwrap();
        std::fs::remove_dir_all(skills).unwrap();
        std::fs::write(skills, "a file in the way").unwrap();
        let connect = |read_only| {
            let error = register_client(client, bin, None, None, read_only).unwrap_err();
            format!("{error:#}")
        };
        let why = connect(true);
        assert!(why.contains("skills could not be installed"), "{why}");
        assert!(!why.contains("Until now"), "{why}");
        let why = connect(false);
        assert!(
            why.contains("From now on it can change your paper account"),
            "{why}"
        );
        assert!(
            why.contains("`stockwise connect antigravity --read-only`"),
            "{why}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn register_client_writes_through_symlink() {
        let tmp = TempHome::new("symlink");
        let bin = Path::new("/usr/local/bin/stockwise");
        let list = clients_with_overrides(&tmp.0, None, None, None);
        let ag = list.iter().find(|c| c.id == "antigravity").unwrap();
        let link = &ag.paths[0];
        let real = ag.paths[1].clone();
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        std::fs::write(&real, "{\"mcpServers\": {}}").unwrap();
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&real, link).unwrap();

        let report = register_client(ag, bin, None, None, false).unwrap();
        assert_eq!(report.status, "connected");
        assert!(
            std::fs::symlink_metadata(link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&real).unwrap()).unwrap();
        assert_eq!(
            v["mcpServers"]["stockwise"]["command"],
            "/usr/local/bin/stockwise"
        );
    }

    #[test]
    fn codex_marker_respects_codex_home_override() {
        let tmp = TempHome::new("codex-home");
        let custom = tmp.0.join("custom-codex");
        let list = clients_with_overrides(&tmp.0, Some(&custom), None, None);
        let codex = list.iter().find(|c| c.id == "codex").unwrap();
        assert_eq!(codex.marker.as_deref(), Some(custom.as_path()));
        assert_eq!(codex.paths, vec![custom.join("config.toml")]);

        // Empty or relative overrides must fall back to home defaults.
        for bad in [Path::new(""), Path::new("relative/dir")] {
            let fallback = clients_with_overrides(&tmp.0, Some(bad), Some(bad), Some(bad));
            let c = fallback.iter().find(|c| c.id == "codex").unwrap();
            assert_eq!(c.marker.as_deref(), Some(tmp.0.join(".codex").as_path()));
        }

        let default_list = clients_with_overrides(&tmp.0, None, None, None);
        let default_codex = default_list.iter().find(|c| c.id == "codex").unwrap();
        assert_eq!(
            default_codex.marker.as_deref(),
            Some(tmp.0.join(".codex").as_path())
        );
    }

    #[test]
    fn merge_toml_handles_comments_multiline_subtables_and_escaping() {
        let input = "desc = \"\"\"\n[mcp_servers.stockwise]\nkeep = true\n\"\"\"\n\n[mcp_servers.stockwise] # old comment\ncommand = \"old\"\nargs = []\n\n[mcp_servers.stockwise.env]\nFOO = \"bar\"\n";
        let merged = merge_toml(input, "/tmp/bad\n\"path", &["mcp"], false).unwrap();
        let doc: toml::Table = toml::from_str(&merged).unwrap();
        assert!(
            doc["desc"]
                .as_str()
                .unwrap()
                .contains("[mcp_servers.stockwise]")
        );
        assert_eq!(
            doc["mcp_servers"]["stockwise"]["command"].as_str(),
            Some("/tmp/bad\n\"path")
        );
        assert_eq!(
            doc["mcp_servers"]["stockwise"]["env"]["FOO"].as_str(),
            Some("bar")
        );
    }

    #[test]
    fn merge_json_remove_does_not_insert_empty_object() {
        let out = merge_json("{}", Format::Zed, "/bin/sw", &["mcp"], true).unwrap();
        let doc: Value = serde_json::from_str(&out).unwrap();
        assert!(doc.get("context_servers").is_none());
    }
}
