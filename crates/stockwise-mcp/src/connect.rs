//! Multi-host MCP configuration installer (`stockwise connect`) covering 14 AI hosts.

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};

/// Embedded agent skill installed into AI hosts that support `SKILL.md` directories.
pub const SKILL: &str = include_str!("../skills/stockwise/SKILL.md");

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
    /// Skills root directory (`<dir>/stockwise/SKILL.md`), if supported.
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
    /// Installed `SKILL.md` path, if written.
    pub skill_path: Option<PathBuf>,
    /// Human-readable detail or manual instruction snippet.
    pub detail: String,
}

/// Enumerate all 14 supported MCP hosts rooted under `home`, honoring standard
/// `CODEX_HOME`, `XDG_CONFIG_HOME`, and `APPDATA` overrides when set.
#[must_use]
pub fn clients(home: &Path) -> Vec<Client> {
    let appdata = std::env::var_os("APPDATA").map(PathBuf::from);
    let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let codex_home = std::env::var_os("CODEX_HOME").map(PathBuf::from);
    clients_with_overrides(
        home,
        codex_home.as_deref(),
        xdg.as_deref(),
        appdata.as_deref(),
    )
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
    let appdata = appdata_override
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join("AppData").join("Roaming"));
    let xdg = xdg_override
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
    let codex_dir = codex_home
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
    let mut root: Value = if text.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(text)
            .context("not plain JSON (comments or trailing commas?); paste the snippet by hand")?
    };
    let obj = root
        .as_object_mut()
        .context("the config file is not a JSON object")?;
    let key = servers_key(format);
    let servers = obj
        .entry(key.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let servers = servers
        .as_object_mut()
        .with_context(|| format!("`{key}` is not a JSON object"))?;
    if remove {
        servers.remove("stockwise");
    } else {
        servers.insert("stockwise".into(), entry_json(format, command, args));
    }
    Ok(serde_json::to_string_pretty(&root)? + "\n")
}

/// Merge (or remove) the `[mcp_servers.stockwise]` table in Codex's `config.toml`,
/// preserving unrelated tables and comments verbatim.
#[must_use]
pub fn merge_toml(text: &str, command: &str, args: &[&str], remove: bool) -> String {
    let header = "[mcp_servers.stockwise]";
    let mut out = String::new();
    let mut skipping = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            skipping = trimmed == header || trimmed.starts_with("[mcp_servers.stockwise.");
        }
        if !skipping {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !remove {
        let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
        if !out.is_empty() && !out.ends_with("\n\n") {
            out.push('\n');
        }
        let escaped_args = args
            .iter()
            .map(|a| format!("\"{}\"", esc(a)))
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!(
            "{header}\ncommand = \"{}\"\nargs = [{escaped_args}]\n",
            esc(command),
        ));
    }
    out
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
    let path = skills_root.join("stockwise").join("SKILL.md");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create skill directory {}", parent.display()))?;
    }
    std::fs::write(&path, SKILL)
        .with_context(|| format!("cannot write skill file {}", path.display()))?;
    Ok(path)
}

/// Register the `stockwise` MCP server (and optional `SKILL.md`) for `client`.
pub fn register_client(client: &Client, bin_path: &Path) -> Result<ConnectReport> {
    let command = bin_path.to_string_lossy().into_owned();
    let args = ["mcp"];

    if client.format == Format::Manual {
        return Ok(ConnectReport {
            client: client.id.to_string(),
            status: "manual".into(),
            config_path: None,
            backup_path: None,
            skill_path: None,
            detail: format!("{}: {} mcp", client.hint, command),
        });
    }

    if client.format == Format::ClaudeCli {
        let skill_path = client.skills.as_deref().map(write_skill).transpose()?;
        let status = std::process::Command::new("claude")
            .args(["mcp", "add", "--scope", "user", "stockwise", "--"])
            .arg(&command)
            .args(args)
            .status();
        return match status {
            Ok(s) if s.success() => Ok(ConnectReport {
                client: client.id.to_string(),
                status: "connected".into(),
                config_path: None,
                backup_path: None,
                skill_path,
                detail: format!("registered via `claude mcp add`: {command} mcp"),
            }),
            Ok(s) => bail!("`claude mcp add` exited with status {s}"),
            Err(e) => bail!("cannot execute `claude` CLI: {e}"),
        };
    }

    let cfg_path = select_config_path(client)?.to_path_buf();
    let write_target = if cfg_path.is_symlink() {
        std::fs::canonicalize(&cfg_path).unwrap_or_else(|_| cfg_path.clone())
    } else {
        cfg_path.clone()
    };

    let existed = write_target.exists();
    let existing = if existed {
        std::fs::read_to_string(&write_target)
            .with_context(|| format!("cannot read config {}", write_target.display()))?
    } else {
        String::new()
    };

    let updated = match client.format {
        Format::CodexToml => merge_toml(&existing, &command, &args, false),
        fmt => merge_json(&existing, fmt, &command, &args, false)?,
    };

    let mut backup_path = None;
    if updated != existing {
        if existed {
            let bak = backup_path_for(&write_target);
            std::fs::copy(&write_target, &bak)
                .with_context(|| format!("cannot write backup {}", bak.display()))?;
            backup_path = Some(bak);
        }
        if let Some(parent) = write_target.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("cannot create directory {}", parent.display()))?;
        }
        std::fs::write(&write_target, &updated)
            .with_context(|| format!("cannot write config {}", write_target.display()))?;
    }

    let skill_path = client.skills.as_deref().map(write_skill).transpose()?;

    Ok(ConnectReport {
        client: client.id.to_string(),
        status: "connected".into(),
        config_path: Some(cfg_path),
        backup_path,
        skill_path,
        detail: format!("registered `{command} mcp`"),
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
    fn embedded_skill_describes_engine_without_tax_or_rsu_references() {
        assert!(SKILL.contains("name: stockwise"));
        assert!(SKILL.contains("stockwise-vault"));
        assert!(SKILL.contains("stockwise.toml"));
        assert!(SKILL.contains("9-Command CLI"));
        let lower = SKILL.to_ascii_lowercase();
        for forbidden in ["tax", "rsu", "capital-gains", "mutual fund", "sip"] {
            assert!(
                !lower.contains(forbidden),
                "SKILL.md must not reference `{forbidden}`"
            );
        }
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

        assert!(merge_json("{ // comment\n }", Format::Zed, "/bin/sw", &["mcp"], false).is_err());
    }

    #[test]
    fn registers_claude_desktop_cursor_antigravity_and_codex_in_temp_home() {
        let tmp = TempHome::new("register");
        let bin = Path::new("/usr/local/bin/stockwise");
        let list = clients_with_overrides(&tmp.0, None, None, None);

        for id in ["claude-desktop", "cursor", "antigravity"] {
            let c = list.iter().find(|c| c.id == id).unwrap();
            let report = register_client(c, bin).unwrap();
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
        let report = register_client(codex, bin).unwrap();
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
        let second = register_client(codex, bin).unwrap();
        assert_eq!(second.backup_path, None);
        let text2 = std::fs::read_to_string(codex_path).unwrap();
        assert_eq!(text2, text);

        // Manual host prints snippet.
        let goose = list.iter().find(|c| c.id == "goose").unwrap();
        let goose_report = register_client(goose, bin).unwrap();
        assert_eq!(goose_report.status, "manual");
        assert!(goose_report.detail.contains("/usr/local/bin/stockwise mcp"));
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

        let report = register_client(ag, bin).unwrap();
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

        let default_list = clients_with_overrides(&tmp.0, None, None, None);
        let default_codex = default_list.iter().find(|c| c.id == "codex").unwrap();
        assert_eq!(
            default_codex.marker.as_deref(),
            Some(tmp.0.join(".codex").as_path())
        );
    }
}
