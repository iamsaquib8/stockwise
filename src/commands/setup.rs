//! `config path|show|init`: the optional config file. `profile`: the
//! investor profile. `feedback`: a pre-filled GitHub issue form.

use super::*;
use crate::config::{self, Source};
use std::path::Path;

/// `config path`: where the config file is (or would be).
pub fn cmd_config_path() -> Result<()> {
    let path = config::path()
        .context("Cannot determine the config directory — set STOCKWISE_CONFIG to a file path")?;
    println!("{}", path.display());
    Ok(())
}

/// `config init [--force]`: write the commented template.
pub fn cmd_config_init(force: bool) -> Result<()> {
    let path = config::path()
        .context("Cannot determine the config directory — set STOCKWISE_CONFIG to a file path")?;
    config::init(&path, force)?;
    println!(
        "  {} Wrote {}",
        "✓".green(),
        path.display().to_string().cyan()
    );
    println!(
        "  {}",
        "Every line is commented out; uncomment one to change a default. \
         `stockwise config show` prints the effective values."
            .dimmed()
    );
    Ok(())
}

/// One effective setting, as `config show --json` prints it.
#[derive(Debug, Serialize)]
pub(crate) struct SettingRow {
    pub(crate) key: String,
    pub(crate) value: String,
    pub(crate) source: Source,
}

fn row(key: &str, value: impl Into<String>, source: Source) -> SettingRow {
    SettingRow {
        key: key.to_string(),
        value: value.into(),
        source,
    }
}

/// Effective settings. `periods` holds each `--period` command with its
/// current default (already including the config file's value).
pub(crate) fn setting_rows(
    market: Market,
    sources: config::CliSources,
    periods: &[(String, String)],
) -> Vec<SettingRow> {
    let cfg = config::get();
    let redis_source = if std::env::var_os("STOCKWISE_REDIS_URL").is_some() {
        Source::Env
    } else if cfg.redis_url.is_some() {
        Source::File
    } else {
        Source::Default
    };
    let home = crate::store::data_dir_location()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|e| format!("unknown ({e:#})"));

    let mut rows = vec![
        row("market", crate::value_name(market), sources.market),
        row("ai", crate::ai::auto_ai_enabled().to_string(), sources.ai),
        row(
            "model",
            crate::ai::model_name(),
            config::setting_source("STOCKWISE_MODEL", |c| c.model.as_ref()),
        ),
        row(
            "ollama_host",
            crate::ai::ollama_url(),
            config::setting_source("OLLAMA_HOST", |c| c.ollama_host.as_ref()),
        ),
        row("redis_url", crate::api::redis_url(), redis_source),
        row(
            "home",
            home,
            config::setting_source("STOCKWISE_HOME", |c| c.home.as_ref()),
        ),
        row(
            "lang",
            crate::i18n::lang().code(),
            match crate::i18n::lang_source() {
                crate::i18n::LangSource::Flag => Source::Flag,
                crate::i18n::LangSource::StockwiseLang => Source::Env,
                crate::i18n::LangSource::Config => Source::File,
                crate::i18n::LangSource::Locale | crate::i18n::LangSource::Default => {
                    Source::Default
                }
            },
        ),
        row(
            "quote_currency",
            crate::market::quote_currency().to_ascii_lowercase(),
            sources.quote_currency,
        ),
        row(
            "portfolio",
            crate::portfolio::active().unwrap_or("default"),
            sources.portfolio,
        ),
        row(
            "ai_provider",
            crate::ai::configured_provider()
                .map_or_else(|e| format!("invalid ({e:#})"), |p| p.name().to_string()),
            config::setting_source("STOCKWISE_AI_PROVIDER", |c| c.ai_provider.as_ref()),
        ),
        row(
            "data_provider",
            config::setting("STOCKWISE_DATA_PROVIDER", |c| c.data_provider.as_ref())
                .unwrap_or_else(|| "yahoo".into()),
            config::setting_source("STOCKWISE_DATA_PROVIDER", |c| c.data_provider.as_ref()),
        ),
        row(
            "lot_method",
            crate::lot_method::LotMethod::configured()
                .unwrap_or_default()
                .name(),
            config::setting_source(crate::lot_method::ENV_VAR, |c| c.lot_method.as_ref()),
        ),
    ];
    let eff_profile = config::effective_profile();
    rows.push(row(
        "profile",
        eff_profile.spec.clone(),
        eff_profile.mode_source,
    ));
    rows.push(row(
        "profile.tax_slab",
        format!("{:.0}%", eff_profile.tax_slab),
        eff_profile.tax_slab_source,
    ));
    rows.push(row(
        "profile.tax_regime",
        eff_profile.tax_regime.as_str(),
        eff_profile.tax_regime_source,
    ));
    rows.push(row(
        "profile.horizon_years",
        eff_profile.horizon_years.to_string(),
        eff_profile.horizon_years_source,
    ));
    rows.push(row(
        "profile.max_stock_weight",
        format!("{:.1}%", eff_profile.max_stock_weight),
        eff_profile.max_stock_weight_source,
    ));
    rows.push(row(
        "profile.max_smallcap_weight",
        format!("{:.1}%", eff_profile.max_smallcap_weight),
        eff_profile.max_smallcap_weight_source,
    ));
    rows.push(row(
        "profile.risk_per_trade",
        format!("{:.2}%", eff_profile.risk_per_trade),
        eff_profile.risk_per_trade_source,
    ));
    for (env, _) in crate::notify::ENV_VARS {
        let Some(key) = config::notify_key(env) else {
            continue;
        };
        let source = if std::env::var(env).is_ok_and(|v| !v.trim().is_empty()) {
            Source::Env
        } else if cfg.notify.contains_key(&key) {
            Source::File
        } else {
            continue;
        };
        let value = if config::is_secret_notify_key(&key) {
            "(set)".to_string()
        } else {
            config::notify_setting(env).unwrap_or_default()
        };
        rows.push(row(&format!("notify.{}", key), value, source));
    }
    // Keys of the providers that back Yahoo up (CoinGecko's is optional):
    // only whether one is set, never its value.
    for kind in [
        crate::providers::ProviderKind::Finnhub,
        crate::providers::ProviderKind::Fmp,
        crate::providers::ProviderKind::CoinGecko,
    ] {
        if let Some(env) = kind
            .key_envs()
            .iter()
            .find(|k| std::env::var(k).is_ok_and(|v| !v.trim().is_empty()))
        {
            rows.push(row(
                &env.to_ascii_lowercase(),
                "(set)".to_string(),
                Source::Env,
            ));
        }
    }
    for (command, period) in periods {
        let source = if cfg.periods.contains_key(command) {
            Source::File
        } else {
            Source::Default
        };
        rows.push(row(&format!("periods.{}", command), period.clone(), source));
    }
    rows
}

/// `config [show]`: the config file's status and every effective setting.
pub fn cmd_config_show(
    market: Market,
    sources: config::CliSources,
    periods: &[(String, String)],
    fmt: Format,
) -> Result<()> {
    let state = config::state();
    let path = state.and_then(|s| s.path.as_ref());
    let (status, error) = match state.map(|s| &s.status) {
        Some(config::Status::Loaded) => ("loaded", None),
        Some(config::Status::Invalid(msg)) => ("invalid", Some(msg.as_str())),
        _ => ("missing", None),
    };
    let rows = setting_rows(market, sources, periods);

    if fmt == Format::Json {
        return output::print_json(&serde_json::json!({
            "path": path.map(|p| p.display().to_string()),
            "status": status,
            "error": error,
            "profile": config::effective_profile(),
            "settings": rows,
        }));
    }

    print_header("StockWise config");
    let path_str = path.map_or("unknown (no config directory)".to_string(), |p| {
        p.display().to_string()
    });
    let note = match status {
        "loaded" => "(loaded)".green().to_string(),
        "invalid" => "(invalid — not used)".red().to_string(),
        _ => "(not found — `stockwise config init` creates one)"
            .dimmed()
            .to_string(),
    };
    print_kv("Config file", &format!("{} {}", path_str, note));
    if let Some(p) = config::exposed_secrets() {
        println!(
            "  {:<28} {}",
            "",
            format!(
                "! holds notification secrets and other users can read it — run `chmod 600 {}`",
                p.display()
            )
            .yellow()
        );
    }
    if let Some(msg) = error {
        for line in msg.lines() {
            println!("  {:<28} {}", "", line.red());
        }
    }
    println!();
    println!(
        "  {:<28} {:<40} {}",
        "Setting".bold(),
        "Value".bold(),
        "Source".bold()
    );
    println!("  {}", "─".repeat(80).dimmed());
    for r in &rows {
        let source = match r.source {
            Source::Default => r.source.to_string().dimmed().to_string(),
            _ => r.source.to_string().cyan().to_string(),
        };
        println!("  {:<28} {:<40} {}", r.key, r.value, source);
    }
    println!(
        "\n  {}",
        "Precedence: flag > environment variable > config file > default.".dimmed()
    );
    println!();
    Ok(())
}

/// Format an [`EffectiveProfile`] table on stdout.
pub fn print_effective_profile(p: &config::EffectiveProfile) {
    print_header(&format!("Investor Profile: {} ({})", p.spec, p.label));
    let fmt_src = |s: Source| match s {
        Source::Default => s.to_string().dimmed().to_string(),
        _ => s.to_string().cyan().to_string(),
    };
    println!(
        "  {:<28} {:<32} {}",
        "Guardrail / Setting".bold(),
        "Effective Value".bold(),
        "Source".bold()
    );
    println!("  {}", "─".repeat(74).dimmed());
    let rows = [
        ("mode", p.mode.as_str().to_string(), p.mode_source),
        ("risk", p.risk.as_str().to_string(), p.risk_source),
        ("tax_slab", format!("{:.0}%", p.tax_slab), p.tax_slab_source),
        (
            "tax_regime",
            p.tax_regime.as_str().to_string(),
            p.tax_regime_source,
        ),
        (
            "horizon_years",
            format!("{}y", p.horizon_years),
            p.horizon_years_source,
        ),
        (
            "max_stock_weight",
            format!("{:.1}%", p.max_stock_weight),
            p.max_stock_weight_source,
        ),
        (
            "max_smallcap_weight",
            format!("{:.1}%", p.max_smallcap_weight),
            p.max_smallcap_weight_source,
        ),
        (
            "risk_per_trade",
            format!("{:.2}%", p.risk_per_trade),
            p.risk_per_trade_source,
        ),
        (
            "default_drift_pct",
            format!("±{:.1}%", p.default_drift_pct),
            p.mode_source,
        ),
        ("auto_explain", p.auto_explain.to_string(), p.mode_source),
        ("screen_presets", p.screen_presets.join(", "), p.mode_source),
        (
            "residence",
            p.residence
                .clone()
                .unwrap_or_else(|| "not set (follows the market)".into()),
            if p.residence.is_some() {
                config::Source::File
            } else {
                config::Source::Default
            },
        ),
    ];
    for (k, v, s) in rows {
        println!("  {:<28} {:<32} {}", k, v, fmt_src(s));
    }
    println!(
        "\n  {}",
        "Guardrails evaluate holdings and stocks against your configured thresholds (never financial advice)."
            .dimmed()
    );
    println!();
}

/// `stockwise profile [show]`: print the active investor profile and guardrails.
pub fn cmd_profile_show(fmt: Format) -> Result<()> {
    let p = config::effective_profile();
    if fmt == Format::Json {
        return output::print_json(&p);
    }
    print_effective_profile(&p);
    Ok(())
}

/// `stockwise profile set [MODE[:RISK]] [...]`: write `[profile]` to `config.toml`.
pub fn cmd_profile_set(
    mode_spec: Option<&str>,
    mut update: config::ProfileUpdate,
    fmt: Format,
) -> Result<()> {
    if let Some(spec_str) = mode_spec {
        let spec = config::parse_profile_spec(spec_str).map_err(|e| anyhow::anyhow!("{e}"))?;
        update.mode = Some(spec.mode);
        if update.risk.is_none() {
            update.risk = Some(spec.effective_risk());
        }
    }
    let path = config::path()
        .context("Cannot determine the config directory — set STOCKWISE_CONFIG to a file path")?;
    config::set_profile(&path, &update)?;

    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("Cannot read {}", path.display()))?;
    let parsed: config::Config =
        toml::from_str(&text).with_context(|| format!("Invalid config file {}", path.display()))?;
    parsed.profile.validate()?;
    let eff = config::EffectiveProfile::from_parts(None, None, &parsed.profile);

    if fmt == Format::Json {
        return output::print_json(&eff);
    }
    println!(
        "  {} Saved profile {} to {}",
        "✓".green(),
        eff.spec.cyan().bold(),
        path.display()
    );
    print_effective_profile(&eff);
    Ok(())
}

/// `stockwise profile reset`: comment out `[profile]` overrides in `config.toml`.
pub fn cmd_profile_reset() -> Result<()> {
    let path = config::path()
        .context("Cannot determine the config directory — set STOCKWISE_CONFIG to a file path")?;
    config::reset_profile(&path)?;
    println!(
        "  {} Reset `[profile]` in {} to defaults (active:med)",
        "✓".green(),
        path.display()
    );
    Ok(())
}

// ── feedback ───────────────────────────────────────────────────────────────

/// Which GitHub issue form `stockwise feedback` opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum FeedbackKind {
    /// Bug report, with the version, OS and install method filled in
    Bug,
    /// Feature request
    Idea,
}

impl FeedbackKind {
    /// The issue form in `.github/ISSUE_TEMPLATE/`.
    fn template(self) -> &'static str {
        match self {
            FeedbackKind::Bug => "bug_report.yml",
            FeedbackKind::Idea => "feature_request.yml",
        }
    }
}

/// How the binary at `exe` was most likely installed, from its path alone
/// (resolve symlinks first: pipx and Homebrew link into `bin` directories).
/// A guess for a bug report; `stockwise update --check` uses the fuller
/// [`crate::selfupdate::detect_channel`], which also reads the environment.
pub(crate) fn install_method(exe: &Path) -> &'static str {
    // Forward slashes and one case, so Windows paths match too.
    let p = exe.to_string_lossy().replace('\\', "/").to_lowercase();
    let dir = p.rsplit_once('/').map_or("", |(d, _)| d);
    if p.contains("/.cargo/bin/") {
        "cargo"
    } else if p.starts_with("/opt/homebrew/")
        || p.contains("/cellar/")
        || p.starts_with("/home/linuxbrew/")
    {
        "Homebrew"
    } else if p.contains("/pipx/venvs/") || p.contains("/uv/tools/") {
        "PyPI"
    } else if dir == "/usr/bin" {
        "deb/rpm"
    } else if p.contains("/.local/bin/") {
        "install.sh"
    } else {
        "unknown"
    }
}

/// `std::env::consts::OS` as people write it.
fn os_label(os: &str) -> &str {
    match os {
        "macos" => "macOS",
        "linux" => "Linux",
        "windows" => "Windows",
        "freebsd" => "FreeBSD",
        "android" => "Android",
        other => other,
    }
}

/// The bug form's `version` value: `0.9.0 (macOS aarch64, cargo)`.
pub(crate) fn feedback_version(version: &str, os: &str, arch: &str, install: &str) -> String {
    format!("{version} ({} {arch}, {install})", os_label(os))
}

/// [`feedback_version`] for the running binary.
fn current_feedback_version() -> String {
    let install = std::env::current_exe()
        .map(|exe| std::fs::canonicalize(&exe).unwrap_or(exe))
        .map_or("unknown", |exe| install_method(&exe));
    feedback_version(
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        install,
    )
}

/// The new-issue URL. GitHub fills an issue-form field from the query
/// parameter named after its id; only the bug form has a `version` field.
/// Nothing else goes in: no symbols, portfolio data or config values.
pub(crate) fn feedback_url(kind: FeedbackKind, version: &str) -> String {
    let url = format!(
        "https://github.com/{}/issues/new?template={}",
        crate::selfupdate::REPO,
        kind.template()
    );
    match kind {
        FeedbackKind::Bug => format!("{url}&version={}", crate::research::url_encode(version)),
        FeedbackKind::Idea => url,
    }
}

/// Open `url` with the system's default handler and wait for the launcher.
fn open_url(url: &str) -> Result<()> {
    use std::process::{Command, Stdio};
    let mut cmd = if cfg!(target_os = "macos") {
        let mut c = Command::new("open");
        c.arg(url);
        c
    } else if cfg!(windows) {
        // Not `cmd /c start`: cmd would split the URL at `&` and expand
        // `%..%`. `serve --open` uses the same handler.
        let mut c = Command::new("rundll32");
        c.arg("url.dll,FileProtocolHandler").arg(url);
        c
    } else {
        let mut c = Command::new("xdg-open");
        c.arg(url);
        c
    };
    let program = cmd.get_program().to_string_lossy().into_owned();
    let status = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .with_context(|| format!("cannot run `{program}`"))?;
    if !status.success() {
        bail!("`{program}` {status}");
    }
    Ok(())
}

/// `stockwise feedback [bug|idea] [--print]`: open a GitHub issue form with
/// the version, OS/arch and install method filled in. Nothing is sent: the
/// user reads the form and submits it, or not. `--print` (or a browser that
/// does not start) prints the URL instead.
pub fn cmd_feedback(kind: FeedbackKind, print: bool) -> Result<()> {
    let url = feedback_url(kind, &current_feedback_version());
    if print {
        println!("{url}");
        return Ok(());
    }
    let form = match kind {
        FeedbackKind::Bug => "bug report form, with your version, OS and install method filled in",
        FeedbackKind::Idea => "feature request form",
    };
    match open_url(&url) {
        Ok(()) => {
            println!("  {} Opened the {form}.", "✓".green());
            println!(
                "  {}",
                "Nothing is sent until you submit it in your browser.".dimmed()
            );
            println!("  {}", url.dimmed());
        }
        Err(e) => {
            eprintln!(
                "  {} Could not open a browser ({e:#}). Open this link instead:",
                "!".yellow()
            );
            println!("{url}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Undo `url_encode`.
    fn decode(s: &str) -> String {
        let bytes = s.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' {
                out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
                i += 3;
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        String::from_utf8(out).unwrap()
    }

    /// The query parameters of `url`, in order.
    fn query(url: &str) -> Vec<(String, String)> {
        let (_, q) = url.split_once('?').expect("a query string");
        q.split('&')
            .map(|kv| {
                let (k, v) = kv.split_once('=').expect("key=value");
                (k.to_string(), v.to_string())
            })
            .collect()
    }

    #[test]
    fn bug_url_holds_only_the_template_and_an_encoded_version() {
        let version = feedback_version("0.9.0", "macos", "aarch64", "cargo");
        assert_eq!(version, "0.9.0 (macOS aarch64, cargo)");
        let url = feedback_url(FeedbackKind::Bug, &version);
        assert!(url.starts_with("https://github.com/iamsaquib8/stockwise/issues/new?"));
        let params = query(&url);
        let keys: Vec<&str> = params.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["template", "version"]);
        assert_eq!(params[0].1, "bug_report.yml");
        let encoded = &params[1].1;
        assert_eq!(encoded, "0.9.0%20%28macOS%20aarch64%2C%20cargo%29");
        assert!(
            encoded
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.~%".contains(&b)),
            "unencoded character in {encoded}"
        );
        assert_eq!(decode(encoded), version);
    }

    #[test]
    fn idea_url_names_only_the_feature_request_form() {
        // feature_request.yml has no `version` field to fill.
        let url = feedback_url(FeedbackKind::Idea, "0.9.0 (Linux x86_64, PyPI)");
        assert_eq!(
            query(&url),
            [("template".to_string(), "feature_request.yml".to_string())]
        );
    }

    #[test]
    fn running_binary_version_names_this_build() {
        let v = current_feedback_version();
        assert!(v.starts_with(&format!("{} (", env!("CARGO_PKG_VERSION"))));
        assert!(v.contains(std::env::consts::ARCH) && v.ends_with(')'));
    }

    #[test]
    fn install_method_from_the_executable_path() {
        for (path, method) in [
            ("/Users/me/.cargo/bin/stockwise", "cargo"),
            ("/home/me/.cargo/bin/stockwise", "cargo"),
            (r"C:\Users\me\.cargo\bin\stockwise.exe", "cargo"),
            (
                "/opt/homebrew/Cellar/stockwise/0.9.0/bin/stockwise",
                "Homebrew",
            ),
            ("/opt/homebrew/bin/stockwise", "Homebrew"),
            (
                "/usr/local/Cellar/stockwise/0.9.0/bin/stockwise",
                "Homebrew",
            ),
            (
                "/home/linuxbrew/.linuxbrew/Cellar/stockwise/0.9.0/bin/stockwise",
                "Homebrew",
            ),
            ("/home/me/.local/pipx/venvs/stockwise/bin/stockwise", "PyPI"),
            (
                "/home/me/.local/share/pipx/venvs/stockwise/bin/stockwise",
                "PyPI",
            ),
            (
                "/home/me/.local/share/uv/tools/stockwise/bin/stockwise",
                "PyPI",
            ),
            (
                r"C:\Users\me\AppData\Roaming\uv\tools\stockwise\Scripts\stockwise.exe",
                "PyPI",
            ),
            ("/usr/bin/stockwise", "deb/rpm"),
            ("/home/me/.local/bin/stockwise", "install.sh"),
            ("/usr/local/bin/stockwise", "unknown"),
            ("/data/data/com.termux/files/usr/bin/stockwise", "unknown"),
            ("/home/me/src/stockwise/target/release/stockwise", "unknown"),
            ("stockwise", "unknown"),
        ] {
            assert_eq!(install_method(Path::new(path)), method, "{path}");
        }
    }

    #[test]
    fn os_labels_read_like_the_os_names() {
        assert_eq!(os_label("macos"), "macOS");
        assert_eq!(os_label("linux"), "Linux");
        assert_eq!(os_label("windows"), "Windows");
        assert_eq!(os_label("openbsd"), "openbsd");
    }
}
