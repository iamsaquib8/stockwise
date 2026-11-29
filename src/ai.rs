use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};

const DEFAULT_OLLAMA_URL: &str = "http://localhost:11434";

/// Ollama server URL. Honours the standard `OLLAMA_HOST` variable, then
/// `ollama_host` in the config file (`host:port` or a full URL), defaulting
/// to the local server.
pub(crate) fn ollama_url() -> String {
    match crate::config::setting("OLLAMA_HOST", |c| c.ollama_host.as_ref()) {
        Some(h) if !h.trim().is_empty() => {
            let h = h.trim().trim_end_matches('/');
            if h.starts_with("http://") || h.starts_with("https://") {
                h.to_string()
            } else {
                format!("http://{}", h)
            }
        }
        _ => DEFAULT_OLLAMA_URL.to_string(),
    }
}

/// Set to `1` to allow plain `http://` to an Ollama server that is not on
/// this computer. Environment only, never the config file.
pub(crate) const ALLOW_REMOTE_OLLAMA_ENV: &str = "STOCKWISE_ALLOW_REMOTE_OLLAMA";

/// The host (and port) of an Ollama URL, without any user:password part.
fn url_host_label(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(u) => match (u.host_str(), u.port()) {
            (Some(h), Some(p)) => format!("{h}:{p}"),
            (Some(h), None) => h.to_string(),
            _ => "an unknown host".to_string(),
        },
        Err(_) => "an unknown host".to_string(),
    }
}

/// True when the URL points at this computer: `localhost`, `127.0.0.0/8` or
/// `::1`. An unparseable URL is not loopback.
pub(crate) fn is_loopback_url(url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(url) else {
        return false;
    };
    let Some(host) = u.host_str() else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host.to_ascii_lowercase().ends_with(".localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Whether the Ollama server named by `OLLAMA_HOST` is somewhere else.
pub(crate) fn ollama_is_remote() -> bool {
    !is_loopback_url(&ollama_url())
}

/// Host of the configured Ollama server, for messages.
pub(crate) fn ollama_host_label() -> String {
    url_host_label(&ollama_url())
}

/// Why Ollama at `url` may not be used: prompts carry holdings, lots and tax
/// figures, and plain HTTP to another machine sends them readable to anyone on
/// the path. `None` when the host is this computer, uses HTTPS, or `allow`
/// (the opt-in) is set.
pub(crate) fn remote_ollama_problem(url: &str, allow: bool) -> Option<String> {
    if is_loopback_url(url) || allow || url.starts_with("https://") {
        return None;
    }
    Some(format!(
        "OLLAMA_HOST points at {}, which is not this computer, over plain http://. StockWise \
         would send your questions and what the tools return (holdings, lots, tax figures) \
         there unencrypted. Use an https:// URL, or a tunnel to localhost, or set {}=1 if you \
         trust that network.",
        url_host_label(url),
        ALLOW_REMOTE_OLLAMA_ENV
    ))
}

fn remote_ollama_allowed() -> bool {
    std::env::var(ALLOW_REMOTE_OLLAMA_ENV).is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

const DEFAULT_MODEL: &str = "qwen3:14b";

/// AI model: `STOCKWISE_MODEL`, then `model` in the config file, then the
/// configured provider's default.
pub(crate) fn model_name() -> String {
    crate::config::setting("STOCKWISE_MODEL", |c| c.model.as_ref())
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| {
            configured_provider()
                .map_or(DEFAULT_MODEL, |p| p.default_model())
                .to_string()
        })
}
const AI_CACHE_PREFIX: &str = "stockwise:ai:";
const AI_CACHE_TTL_SECS: i64 = 3600; // 1 hour for AI responses
/// Upper bound on a cloud model's answer. The prompts ask for a few
/// sentences; this only stops a runaway response.
pub(crate) const CLOUD_MAX_TOKENS: u32 = 16_000;

/// Where AI requests go. Ollama (local) is the default; the cloud providers
/// are used only when `STOCKWISE_AI_PROVIDER` names one, and then only for
/// `report` or with `--ai` — the same opt-in as local AI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AiProvider {
    Ollama,
    OpenAi,
    Anthropic,
    Gemini,
}

impl AiProvider {
    /// Parse `STOCKWISE_AI_PROVIDER` (case-insensitive; empty means Ollama).
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "ollama" | "local" => Some(AiProvider::Ollama),
            "openai" | "chatgpt" => Some(AiProvider::OpenAi),
            "anthropic" | "claude" => Some(AiProvider::Anthropic),
            "gemini" | "google" => Some(AiProvider::Gemini),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            AiProvider::Ollama => "Ollama",
            AiProvider::OpenAi => "OpenAI",
            AiProvider::Anthropic => "Anthropic",
            AiProvider::Gemini => "Google Gemini",
        }
    }

    /// Environment variable holding the API key (none for Ollama).
    pub fn key_env(self) -> Option<&'static str> {
        match self {
            AiProvider::Ollama => None,
            AiProvider::OpenAi => Some("OPENAI_API_KEY"),
            AiProvider::Anthropic => Some("ANTHROPIC_API_KEY"),
            AiProvider::Gemini => Some("GEMINI_API_KEY"),
        }
    }

    /// Model used when `STOCKWISE_MODEL` is not set.
    pub fn default_model(self) -> &'static str {
        match self {
            AiProvider::Ollama => DEFAULT_MODEL,
            AiProvider::OpenAi => OPENAI_DEFAULT_MODEL,
            AiProvider::Anthropic => ANTHROPIC_DEFAULT_MODEL,
            AiProvider::Gemini => GEMINI_DEFAULT_MODEL,
        }
    }

    fn default_base_url(self) -> String {
        match self {
            AiProvider::Ollama => ollama_url(),
            AiProvider::OpenAi => "https://api.openai.com".into(),
            AiProvider::Anthropic => "https://api.anthropic.com".into(),
            AiProvider::Gemini => "https://generativelanguage.googleapis.com".into(),
        }
    }

    pub fn is_cloud(self) -> bool {
        self != AiProvider::Ollama
    }
}

const OPENAI_DEFAULT_MODEL: &str = "gpt-6.1-sol";
const ANTHROPIC_DEFAULT_MODEL: &str = "claude-opus-5-5";
const GEMINI_DEFAULT_MODEL: &str = "gemini-3.8-flash";
const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Claude models that take server-side refusal fallbacks (`fallbacks:
/// "default"`); other models reject or ignore the parameter.
const ANTHROPIC_FALLBACK_MODELS: &[&str] = &[
    "claude-fable-5-1",
    "claude-fable-5",
    "claude-opus-5-5",
    "claude-opus-5",
    "claude-sonnet-5-5",
];
const ANTHROPIC_FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";

/// The configured provider: `STOCKWISE_AI_PROVIDER`, defaulting to Ollama.
/// An unknown value is an error rather than a silent fallback, so a typo
/// never sends data somewhere unexpected — or nowhere when the user expects
/// a cloud model.
pub fn configured_provider() -> Result<AiProvider> {
    let raw = crate::config::setting("STOCKWISE_AI_PROVIDER", |c| c.ai_provider.as_ref())
        .unwrap_or_default();
    AiProvider::parse(&raw).with_context(|| {
        format!(
            "Unknown STOCKWISE_AI_PROVIDER '{}' — use ollama, openai, anthropic or gemini",
            raw.trim()
        )
    })
}

/// Print, once per run, that a prompt is about to leave the machine.
fn notify_cloud_send(provider: AiProvider, model: &str) {
    static SHOWN: AtomicBool = AtomicBool::new(false);
    if !SHOWN.swap(true, Ordering::Relaxed) {
        eprintln!("{}", cloud_notice(provider, model));
    }
}

/// The notice before the first cloud request. `ask` and `report portfolio`
/// can send holdings, lots and tax figures, so it says so.
fn cloud_notice(provider: AiProvider, model: &str) -> String {
    format!(
        "  \u{24d8} Sending this request's data to {} ({}): market data, and your portfolio if a tool reads it. Unset STOCKWISE_AI_PROVIDER to keep AI local.",
        provider.name(),
        model
    )
}

#[derive(Serialize)]
struct OllamaRequest {
    model: String,
    prompt: String,
    stream: bool,
}

#[derive(Deserialize)]
struct OllamaResponse {
    response: Option<String>,
    error: Option<String>,
}

/// Whether analysis commands (analyze, technical, compare, screen, backtest,
/// deep) append an AI section. Off by default: a local model turns a
/// sub-second command into a 40–60 second one. Enabled by `--ai` or
/// `STOCKWISE_AI=1`. `report` always uses AI.
static AUTO_AI: AtomicBool = AtomicBool::new(false);

pub fn set_auto_ai(enabled: bool) {
    AUTO_AI.store(enabled, Ordering::Relaxed);
}

pub fn auto_ai_enabled() -> bool {
    AUTO_AI.load(Ordering::Relaxed)
}

fn hash_prompt(model: &str, prompt: &str) -> String {
    let mut hasher = DefaultHasher::new();
    PROMPT_VERSION.hash(&mut hasher);
    model.hash(&mut hasher);
    prompt.hash(&mut hasher);
    format!("{:x}", hasher.finish())
}

pub struct AiClient {
    client: reqwest::Client,
    provider: AiProvider,
    model: String,
    api_key: Option<String>,
    base_url: String,
    /// The user asked for this AI output directly (`report`), so a cloud
    /// provider may be used without `--ai`.
    explicit: bool,
    /// An invalid `STOCKWISE_AI_PROVIDER`: AI stays off and this says why.
    config_error: Option<String>,
    redis: Option<redis::aio::MultiplexedConnection>,
}

/// Retries after a rate limit or overload, on top of the first request.
const AI_RETRIES: u32 = 3;
/// The longest a `Retry-After` header may make a command wait.
const AI_RETRY_MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Rate limited (429), unavailable (503) or overloaded (529, Anthropic).
fn is_retryable_ai_status(status: u16) -> bool {
    // Timeouts, rate limits, server errors and Anthropic's "overloaded".
    // Never 400, 401, 403 or 404: retrying cannot fix the request or key.
    matches!(status, 408 | 429 | 500 | 502 | 503 | 504 | 529)
}

fn parse_http_date_wait(raw: &str, now: chrono::DateTime<chrono::Utc>) -> Option<f64> {
    let s = raw.trim();
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(s) {
        let secs = (dt.with_timezone(&chrono::Utc) - now).num_milliseconds() as f64 / 1000.0;
        return Some(secs.max(0.0));
    }
    let stripped = s
        .strip_suffix(" GMT")
        .or_else(|| s.strip_suffix(" UTC"))
        .unwrap_or(s);
    for fmt in [
        "%a, %d %b %Y %H:%M:%S",
        "%A, %d-%b-%y %H:%M:%S",
        "%a %b %e %H:%M:%S %Y",
        "%a %b %d %H:%M:%S %Y",
    ] {
        if let Ok(ndt) = chrono::NaiveDateTime::parse_from_str(stripped.trim(), fmt) {
            let secs = (ndt.and_utc() - now).num_milliseconds() as f64 / 1000.0;
            return Some(secs.max(0.0));
        }
    }
    None
}

fn ai_retry_wait_at(
    attempt: u32,
    retry_after: Option<&str>,
    now: chrono::DateTime<chrono::Utc>,
) -> std::time::Duration {
    let backoff = std::time::Duration::from_secs(2u64 << attempt.min(4));
    let max_secs = AI_RETRY_MAX_WAIT.as_secs_f64();
    retry_after
        .and_then(|v| {
            let s = v.trim();
            s.parse::<f64>()
                .ok()
                .filter(|x| x.is_finite() && *x >= 0.0)
                .or_else(|| parse_http_date_wait(s, now))
        })
        .map(|s| std::time::Duration::from_secs_f64(s.clamp(0.0, max_secs)))
        .unwrap_or(backoff)
        .min(AI_RETRY_MAX_WAIT)
}

/// How long to wait before retry `attempt` (0-based): `Retry-After` seconds
/// or HTTP-date when given (clamped to [`AI_RETRY_MAX_WAIT`] before `Duration`
/// conversion), else 2, 4, 8 seconds.
fn ai_retry_wait(attempt: u32, retry_after: Option<&str>) -> std::time::Duration {
    ai_retry_wait_at(attempt, retry_after, chrono::Utc::now())
}

impl AiClient {
    /// Client for optional AI sections. With a cloud provider it only
    /// generates when `--ai` is on (see `is_available`).
    pub async fn connect() -> Self {
        let mut ai = Self::new();
        ai.redis = crate::api::connect_redis().await;
        ai
    }

    /// Client for a command whose whole purpose is AI output (`report`):
    /// running it is the opt-in, so a configured cloud provider is used even
    /// without `--ai`.
    pub async fn connect_explicit() -> Self {
        let mut ai = Self::connect().await;
        ai.explicit = true;
        ai
    }

    // Sync constructor for backward compat (no Redis)
    pub fn new() -> Self {
        match configured_provider() {
            Ok(provider) => {
                let mut ai = Self::with_provider(provider, None, None);
                // Refuse plain http:// to another machine before anything is sent.
                if provider == AiProvider::Ollama
                    && let Some(problem) =
                        remote_ollama_problem(&ollama_url(), remote_ollama_allowed())
                {
                    ai.config_error = Some(problem);
                }
                ai
            }
            // Never guess where to send data: AI stays off until it's fixed.
            Err(e) => {
                let mut ai = Self::with_provider(AiProvider::Ollama, None, None);
                ai.config_error = Some(format!("{:#}", e));
                ai
            }
        }
    }

    /// Build a client for `provider`. `base_url` overrides the API endpoint
    /// (tests point it at a local mock server).
    pub fn with_provider(
        provider: AiProvider,
        api_key: Option<String>,
        base_url: Option<String>,
    ) -> Self {
        let model = crate::config::setting("STOCKWISE_MODEL", |c| c.model.as_ref())
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| provider.default_model().to_string());
        let api_key = api_key.or_else(|| {
            provider
                .key_env()
                .and_then(|k| std::env::var(k).ok())
                .map(|k| k.trim().to_string())
                .filter(|k| !k.is_empty())
        });
        Self {
            client: reqwest::Client::builder()
                // Long enough for a full CLOUD_MAX_TOKENS answer from a slow
                // or reasoning model, which the provider bills either way.
                .timeout(std::time::Duration::from_secs(600))
                .build()
                .unwrap(),
            provider,
            model,
            api_key,
            base_url: base_url.unwrap_or_else(|| provider.default_base_url()),
            explicit: false,
            config_error: None,
            redis: None,
        }
    }

    /// True when auto-AI is enabled (`--ai`) and the provider can answer.
    pub async fn auto_available(&self) -> bool {
        auto_ai_enabled() && self.is_available().await
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn provider(&self) -> AiProvider {
        self.provider
    }

    pub fn has_api_key(&self) -> bool {
        self.api_key.is_some()
    }

    /// The `STOCKWISE_AI_PROVIDER` problem that keeps AI off, if any.
    pub fn config_error(&self) -> Option<&str> {
        self.config_error.as_deref()
    }

    /// Whether the configured model is pulled on the Ollama server.
    /// `None` when the server can't be reached.
    pub async fn has_model(&self) -> Option<bool> {
        let tags: serde_json::Value = self
            .client
            .get(format!("{}/api/tags", ollama_url()))
            .timeout(std::time::Duration::from_secs(2))
            .send()
            .await
            .ok()?
            .json()
            .await
            .ok()?;
        let wanted = &self.model;
        Some(
            tags["models"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| m["name"].as_str())
                .any(|name| name == wanted || name == format!("{wanted}:latest")),
        )
    }

    /// Whether AI output can be generated now. Ollama: the server answers.
    /// Cloud: an API key is set and the user opted in — `--ai` or a command
    /// that is explicitly about AI (`report`). Never probes a cloud API.
    pub async fn is_available(&self) -> bool {
        if self.config_error.is_some() {
            return false;
        }
        if self.provider.is_cloud() {
            return self.api_key.is_some() && (self.explicit || auto_ai_enabled());
        }
        self.client
            .get(format!("{}/api/tags", ollama_url()))
            // Probe quickly so an unreachable OLLAMA_HOST never stalls a command.
            .timeout(std::time::Duration::from_secs(2))
            .send()
            .await
            .is_ok()
    }

    /// Why `report` can't run, for its error message.
    pub fn unavailable_reason(&self) -> String {
        if let Some(e) = &self.config_error {
            return e.clone();
        }
        match self.provider.key_env() {
            Some(key) if self.api_key.is_none() => format!(
                "{} is selected (STOCKWISE_AI_PROVIDER) but {} is not set; set it, or unset STOCKWISE_AI_PROVIDER to use local Ollama",
                self.provider.name(),
                key
            ),
            Some(_) => format!(
                "{} is configured but not enabled for this command — add --ai",
                self.provider.name()
            ),
            None => format!(
                "Reports need a local AI model, but Ollama is not reachable. Install it from \
                 https://ollama.com, then run `ollama serve` and `ollama pull {}` \
                 (set STOCKWISE_MODEL to use another model, OLLAMA_HOST for a remote server, \
                 or STOCKWISE_AI_PROVIDER for a cloud provider).",
                self.model
            ),
        }
    }

    async fn cache_get(&mut self, key: &str) -> Option<String> {
        if let Some(ref mut conn) = self.redis {
            redis::cmd("GET")
                .arg(key)
                .query_async::<Option<String>>(conn)
                .await
                .ok()
                .flatten()
        } else {
            None
        }
    }

    async fn cache_set(&mut self, key: &str, value: &str) {
        if let Some(ref mut conn) = self.redis {
            let _: Result<(), _> = redis::cmd("SETEX")
                .arg(key)
                .arg(AI_CACHE_TTL_SECS)
                .arg(value)
                .query_async(conn)
                .await;
        }
    }

    pub async fn generate(&mut self, prompt: &str) -> Result<String> {
        // Cloud answers are cached under a provider-qualified key; Ollama
        // keeps its original keys.
        let cache_model = if self.provider.is_cloud() {
            format!("{}:{}", self.provider.name(), self.model)
        } else {
            self.model.clone()
        };
        let cache_key = format!("{}{}", AI_CACHE_PREFIX, hash_prompt(&cache_model, prompt));
        if let Some(cached) = self.cache_get(&cache_key).await
            && validate_ai_commentary(prompt, &cached).is_ok()
        {
            return Ok(cached);
        }

        let response_text = match self.provider {
            AiProvider::Ollama => self.generate_ollama(prompt).await?,
            cloud => {
                let key = self.api_key.clone().with_context(|| {
                    format!(
                        "STOCKWISE_AI_PROVIDER={} needs {}",
                        cloud.name(),
                        cloud.key_env().unwrap_or_default()
                    )
                })?;
                notify_cloud_send(cloud, &self.model);
                match cloud {
                    AiProvider::OpenAi => self.generate_openai(&key, prompt).await?,
                    AiProvider::Anthropic => self.generate_anthropic(&key, prompt).await?,
                    AiProvider::Gemini => self.generate_gemini(&key, prompt).await?,
                    AiProvider::Ollama => unreachable!("handled above"),
                }
            }
        };

        // Strip qwen3 <think>...</think> tags
        let cleaned = strip_think_tags(&response_text);
        let result = cleaned.trim().to_string();

        if result.is_empty() {
            bail!(
                "{} returned an empty response (model '{}')",
                self.provider.name(),
                self.model
            );
        }
        validate_ai_commentary(prompt, &result)?;
        // Cache to Redis (1 hour TTL)
        self.cache_set(&cache_key, &result).await;

        Ok(result)
    }

    async fn generate_ollama(&self, prompt: &str) -> Result<String> {
        {
            use std::io::IsTerminal;
            if std::io::stderr().is_terminal() {
                eprintln!(
                    "  \u{27f3} Asking {} via Ollama (local models can take a minute)...",
                    self.model
                );
            }
        }

        let req = OllamaRequest {
            model: self.model.clone(),
            prompt: prompt.to_string(),
            stream: false,
        };

        let raw: String = self
            .client
            .post(format!("{}/api/generate", self.base_url))
            .json(&req)
            .send()
            .await
            .context("Failed to connect to Ollama. Is it running? (ollama serve)")?
            .text()
            .await
            .context("Failed to read Ollama response")?;

        Ok(
            if let Ok(resp) = serde_json::from_str::<OllamaResponse>(&raw) {
                if let Some(err) = resp.error {
                    if err.contains("not found") {
                        bail!(
                            "Ollama model '{}' is not installed. Run: ollama pull {}  (or set STOCKWISE_MODEL)",
                            self.model,
                            self.model
                        );
                    }
                    bail!("Ollama error: {}", err);
                }
                resp.response.unwrap_or_default()
            } else {
                let mut combined = String::new();
                for line in raw.lines() {
                    if let Ok(obj) = serde_json::from_str::<OllamaResponse>(line)
                        && let Some(r) = obj.response
                    {
                        combined.push_str(&r);
                    }
                }
                combined
            },
        )
    }

    /// POST a JSON body to a cloud API and return the parsed reply, turning
    /// an HTTP error into the provider's own error message. The key travels
    /// only in `headers`, never in the URL, so it can't leak into errors.
    ///
    /// A timeout, rate limit, server error or overload (HTTP 408, 429, 500,
    /// 502, 503, 504, 529) or a failed connection is retried up to
    /// `AI_RETRIES` times, waiting as long as `Retry-After` asks (at most
    /// `AI_RETRY_MAX_WAIT`) or 2, 4, 8 seconds.
    async fn post_json(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        let mut attempt = 0;
        loop {
            let mut req = self.client.post(url).json(body);
            for (name, value) in headers {
                req = req.header(*name, *value);
            }
            let started = std::time::Instant::now();
            let sent = req.send().await;
            crate::netlog::request(
                self.provider.name(),
                url,
                sent.as_ref().ok().map(|r| r.status().as_u16()),
                started.elapsed(),
            );
            let resp = match sent {
                Ok(r) => r,
                // The request never reached a cloud provider: safe to resend.
                // A local model that is not running fails at once.
                Err(e)
                    if e.is_connect()
                        && attempt < AI_RETRIES
                        && self.provider.key_env().is_some() =>
                {
                    let wait = ai_retry_wait(attempt, None);
                    eprintln!(
                        "  Could not reach {}; retrying in {}s…",
                        self.provider.name(),
                        wait.as_secs()
                    );
                    tokio::time::sleep(wait).await;
                    attempt += 1;
                    continue;
                }
                Err(e) => {
                    return Err(anyhow::anyhow!(
                        "Could not reach {}: {}",
                        self.provider.name(),
                        e.without_url()
                    ));
                }
            };
            let status = resp.status();
            // A local model's server error is its own failure (a model that
            // does not fit in memory, say): only busy answers are retried.
            let cloud = self.provider.key_env().is_some();
            let retryable = is_retryable_ai_status(status.as_u16())
                && (cloud || matches!(status.as_u16(), 429 | 503 | 529));
            if retryable && attempt < AI_RETRIES {
                let wait = ai_retry_wait(
                    attempt,
                    resp.headers()
                        .get(reqwest::header::RETRY_AFTER)
                        .and_then(|v| v.to_str().ok()),
                );
                eprintln!(
                    "  {} is busy (HTTP {}); retrying in {}s…",
                    self.provider.name(),
                    status.as_u16(),
                    wait.as_secs()
                );
                tokio::time::sleep(wait).await;
                attempt += 1;
                continue;
            }
            let text = resp
                .text()
                .await
                .with_context(|| format!("Failed to read the {} response", self.provider.name()))?;
            let json: serde_json::Value =
                serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
            if !status.is_success() {
                let hint = if is_retryable_ai_status(status.as_u16()) {
                    " (still rate limited after retries; wait a minute and try again)"
                } else {
                    ""
                };
                bail!(
                    "{} returned HTTP {}: {}{}",
                    self.provider.name(),
                    status.as_u16(),
                    cloud_error_message(&json).unwrap_or("no error details"),
                    hint
                );
            }
            if json.is_null() {
                bail!(
                    "{} returned a response that is not JSON",
                    self.provider.name()
                );
            }
            return Ok(json);
        }
    }

    async fn generate_openai(&self, key: &str, prompt: &str) -> Result<String> {
        let body = serde_json::json!({
            "model": self.model,
            "input": prompt,
            // Don't keep the prompt (market data, holdings) on OpenAI's side.
            "store": false,
        });
        let auth = format!("Bearer {}", key);
        let json = self
            .post_json(
                &format!("{}/v1/responses", self.base_url),
                &[("authorization", &auth)],
                &body,
            )
            .await?;
        parse_openai_response(&json)
    }

    async fn generate_anthropic(&self, key: &str, prompt: &str) -> Result<String> {
        let mut body = serde_json::json!({
            "model": self.model,
            "max_tokens": CLOUD_MAX_TOKENS,
            "messages": [{"role": "user", "content": prompt}],
        });
        let mut headers = vec![("x-api-key", key), ("anthropic-version", ANTHROPIC_VERSION)];
        // Retry a safety-classifier decline on Anthropic's recommended
        // fallback model instead of failing the command.
        if ANTHROPIC_FALLBACK_MODELS.contains(&self.model.as_str()) {
            body["fallbacks"] = serde_json::json!("default");
            headers.push(("anthropic-beta", ANTHROPIC_FALLBACK_BETA));
        }
        let json = self
            .post_json(&format!("{}/v1/messages", self.base_url), &headers, &body)
            .await?;
        parse_anthropic_response(&json)
    }

    async fn generate_gemini(&self, key: &str, prompt: &str) -> Result<String> {
        let body = serde_json::json!({
            "contents": [{"role": "user", "parts": [{"text": prompt}]}],
        });
        let url = format!(
            "{}/v1beta/models/{}:generateContent",
            self.base_url, self.model
        );
        let json = self
            .post_json(&url, &[("x-goog-api-key", key)], &body)
            .await?;
        parse_gemini_response(&json)
    }

    pub async fn analyze_stock(&mut self, data: &StockData) -> Result<String> {
        self.generate(&prompts::analyze_stock(data)).await
    }

    pub async fn generate_intraday_report(&mut self, report_data: &str) -> Result<String> {
        self.generate(&prompts::intraday_report(report_data)).await
    }

    pub async fn generate_longterm_report(&mut self, report_data: &str) -> Result<String> {
        self.generate(&prompts::longterm_report(report_data)).await
    }

    /// Quick 2-3 sentence observation for any data context (fast, for inline use)
    pub async fn quick_insight(&mut self, context: &str) -> Result<String> {
        self.generate(&prompts::quick_insight(context)).await
    }

    /// Technical analysis interpretation
    pub async fn interpret_technicals(&mut self, data: &str) -> Result<String> {
        self.generate(&prompts::technicals(data)).await
    }

    /// Compare two or more stocks
    pub async fn compare_stocks(&mut self, data: &str) -> Result<String> {
        self.generate(&prompts::compare(data)).await
    }

    /// Backtest interpretation
    pub async fn interpret_backtest(&mut self, data: &str) -> Result<String> {
        self.generate(&prompts::backtest(data)).await
    }

    /// Screen results analysis
    pub async fn analyze_screen(&mut self, data: &str) -> Result<String> {
        self.generate(&prompts::screen(data)).await
    }

    pub async fn generate_portfolio_report(&mut self, report_data: &str) -> Result<String> {
        self.generate(&prompts::portfolio_report(report_data)).await
    }
}

/// Bumped whenever the prompts change, and part of every cache key, so an
/// answer cached under older wording (v1 asked for BUY/HOLD/SELL verdicts;
/// v2 forbade naming the engine's action) is never shown again.
pub const PROMPT_VERSION: u32 = 4;

/// Printed under every AI section.
pub const DISCLAIMER: &str = "AI-generated educational analysis, not investment advice. \
     Authoritative actions come only from StockWise's rule-based engine; AI commentary is \
     validated against that action policy and is not authorized to make its own calls. \
     StockWise is not a SEBI-registered investment adviser or research analyst; you can lose money.";

/// Extract the deterministic engine action label supplied in `prompt`, if any.
pub fn supplied_action_kind(prompt: &str) -> Option<&'static str> {
    let marker = "StockWise's rule-based action";
    let pos = prompt.find(marker)?;
    let after = &prompt[pos + marker.len()..];
    let body = after
        .split_once('\n')
        .map(|(_, rest)| rest)
        .unwrap_or(after)
        .trim_start();
    if body.starts_with("NO CALL") {
        return Some("NO CALL");
    }
    let first = body
        .split(|c: char| !c.is_ascii_alphabetic())
        .next()
        .unwrap_or("");
    match first {
        "BUY" => Some("BUY"),
        "WATCH" => Some("WATCH"),
        "AVOID" => Some("AVOID"),
        "ADD" => Some("ADD"),
        "HOLD" => Some("HOLD"),
        "TRIM" => Some("TRIM"),
        "EXIT" => Some("EXIT"),
        _ => None,
    }
}

/// Reject AI commentary that invents an action call when none was supplied or
/// contradicts the deterministic engine's action.
pub fn validate_ai_commentary(prompt: &str, response: &str) -> Result<()> {
    let allowed = supplied_action_kind(prompt);
    const CALL_TOKENS: &[&str] = &[
        "BUY", "SELL", "HOLD", "ADD", "TRIM", "EXIT", "AVOID", "WATCH",
    ];
    for token in response.split(|c: char| !c.is_ascii_alphanumeric()) {
        if CALL_TOKENS.contains(&token) && Some(token) != allowed {
            match allowed {
                Some(exp) => {
                    bail!("AI commentary contradicted engine action {exp} by emitting {token}")
                }
                None => bail!(
                    "AI commentary introduced an unauthorized action call ({token}) when no engine action was supplied"
                ),
            }
        }
    }
    let lower = response.to_ascii_lowercase();
    let check_phrases = |phrases: &[&str], target: &str| -> Result<()> {
        if phrases.iter().any(|p| lower.contains(p)) && allowed != Some(target) {
            match allowed {
                Some(exp) => bail!(
                    "AI commentary contradicted engine action {exp} with a {target} recommendation"
                ),
                None => bail!("AI commentary introduced an unauthorized {target} recommendation"),
            }
        }
        Ok(())
    };
    check_phrases(
        &[
            "you should buy",
            "recommend buying",
            "recommendation: buy",
            "verdict: buy",
            "rating: buy",
            "action: buy",
            "strong buy",
        ],
        "BUY",
    )?;
    check_phrases(
        &[
            "you should sell",
            "recommend selling",
            "recommendation: sell",
            "verdict: sell",
            "rating: sell",
            "action: sell",
            "strong sell",
        ],
        "EXIT",
    )?;
    check_phrases(
        &[
            "you should hold",
            "recommend holding",
            "recommendation: hold",
            "verdict: hold",
            "rating: hold",
            "action: hold",
        ],
        "HOLD",
    )?;
    check_phrases(
        &[
            "you should avoid",
            "recommend avoiding",
            "recommendation: avoid",
            "verdict: avoid",
            "rating: avoid",
            "action: avoid",
        ],
        "AVOID",
    )?;
    Ok(())
}

/// The prompts behind every AI section. Each starts with [`prompts::RULES`]:
/// the model explains signals, risks and what to watch, and explains the
/// action computed by `crate::action` when one is given. It never makes,
/// changes or overrides a call and never invents a price level: actions
/// come only from the deterministic engine.
pub mod prompts {
    use super::StockData;

    /// Common rules every prompt starts with.
    pub const RULES: &str = "You write short, educational market commentary for StockWise, an \
open-source tool for individual investors. Rules:
- Explain what the data shows: signals, trends, valuation context, risks, and what to watch next.
- Use plain, conditional language (\"the indicators point to...\", \"a risk is...\", \"if X, then Y\").
- Actions come only from StockWise's rule-based engine. When the data includes an ACTION, explain \
it with its reasons, invalidation price and review date exactly as given; never change, upgrade, \
soften or reverse it. When no ACTION is given, never tell the reader to buy, sell, hold, \
accumulate, trim, enter, exit or avoid anything and give no ratings such as BUY, SELL or HOLD.
- Never invent price targets, entry or exit levels, stop-losses, position sizes or allocations; \
quote only levels the data gives.
- Do not pick a single best investment or a winner.
- Stick to the data given and say when it is missing or too thin to judge. No hype, no guarantees.
- Do not add a disclaimer; StockWise prints one.

";

    fn with_rules(task: String) -> String {
        format!("{RULES}{task}")
    }

    fn num(v: Option<f64>, decimals: usize) -> String {
        v.map_or("N/A".to_string(), |v| format!("{v:.decimals$}"))
    }

    pub fn analyze_stock(data: &StockData) -> String {
        with_rules(format!(
            r#"Explain this stock's numbers for a reader learning to analyse companies.

Stock: {} ({})
Price: {:.2} | Change: {:+.2}%
P/E: {} | Forward P/E: {} | P/B: {}
52-Week: {:.2} - {:.2}
Market Cap: {:.0}
EPS TTM: {} | EPS Forward: {}
Dividend Yield: {}%
50-Day MA: {:.2} | 200-Day MA: {:.2}
RSI: {} | Beta: {}
Sector: {} | Industry: {}

In 3-4 sentences cover:
1. Valuation in context (how the multiples compare with the stock's growth and typical ranges)
2. What the trend and momentum signals show
3. The main risks visible in the data
4. What to watch next, short term and long term"#,
            data.symbol,
            data.name,
            data.price,
            data.change_pct,
            num(data.pe, 1),
            num(data.forward_pe, 1),
            num(data.pb, 1),
            data.week52_low,
            data.week52_high,
            data.market_cap,
            num(data.eps_ttm, 2),
            num(data.eps_fwd, 2),
            num(data.div_yield.map(|v| v * 100.0), 2),
            data.ma50,
            data.ma200,
            num(data.rsi, 0),
            num(data.beta, 2),
            data.sector,
            data.industry,
        )) + &data.action.as_deref().map_or(String::new(), |a| {
            format!(
                "\n\nStockWise's rule-based action (explain it with these reasons; do not change it):\n{a}"
            )
        })
    }

    pub fn intraday_report(report_data: &str) -> String {
        with_rules(format!(
            r#"These are today's intraday scan results. Write market notes for the session.

{report_data}

In 5-7 sentences cover:
1. The market regime and overall tone in the data
2. The 2-3 names with the strongest signals, which signals they are, and what would weaken them
3. Sectors showing unusual strength or weakness
4. The main risks to watch today
5. How reliable these signals look (sample size, agreement between strategies)

Mention price levels only as levels the data shows (recent highs, lows, averages)."#
        ))
    }

    pub fn longterm_report(report_data: &str) -> String {
        with_rules(format!(
            r#"These are long-term scores for a set of stocks. Write research notes on them.

{report_data}

Cover, concisely:
1. Which names score highest and which factors drive their scores
2. Macro and sector risks that could affect the group
3. How concentrated or diversified the high scorers are (sectors, styles)
4. What could change the picture over the next year
5. Red flags or weak spots in the data"#
        ))
    }

    pub fn quick_insight(context: &str) -> String {
        with_rules(format!(
            "In 2-3 sentences, give an educational observation about this data, with specific numbers.\n\n{context}"
        ))
    }

    pub fn technicals(data: &str) -> String {
        with_rules(format!(
            r#"Interpret these technical indicators together.

{data}

In 3-4 sentences:
1. Do the indicators agree or conflict, and what does that usually mean?
2. Which scenarios are possible next (if/then), and which signals would confirm each?
3. Which levels in the data are worth watching?"#
        ))
    }

    pub fn compare(data: &str) -> String {
        with_rules(format!(
            r#"Compare these stocks.

{data}

In 3-4 sentences: how do they differ on valuation, growth and risk, which looks stronger on each measure, and what trade-offs does a reader face between them? Do not name an overall pick."#
        ))
    }

    pub fn backtest(data: &str) -> String {
        with_rules(format!(
            r#"Interpret these backtest results.

{data}

In 3-4 sentences: how robust do the results look (number of trades, drawdown, versus the stock's own return over the period)? In which market conditions would the strategy tend to work or fail? What are the key risks, and what would be worth testing next? Remember that past results do not predict future ones."#
        ))
    }

    pub fn screen(data: &str) -> String {
        with_rules(format!(
            r#"These stocks passed a screen. Explain the results.

{data}

In 3-4 sentences: which names stand out on the screened measures and why, which could be value traps or data artefacts, and what a reader should check before relying on the screen?"#
        ))
    }

    pub fn portfolio_report(report_data: &str) -> String {
        with_rules(format!(
            r#"Review this portfolio's data as educational notes for its owner.

{report_data}

Cover, concisely:
1. Overall picture: gains and losses, and how they are spread
2. Concentration: the largest positions and how much of the value they are
3. Holdings whose data stands out (large moves, high valuations, missing prices) and why
4. Exposures the portfolio has little or none of (sectors, asset types), described, not prescribed
5. Risks worth understanding and what to watch"#
        ))
    }

    /// `stockwise ask`: the system prompt of the tool-calling assistant.
    /// `market` is the `-m` code bare tickers resolve in.
    /// `profile`: one line on the user's investor profile. `can_change`:
    /// the workspace tools (watchlist, alerts, goals, notes, profile) are on.
    pub fn ask(market: &str, today: &str, profile: &str, can_change: bool) -> String {
        let tools = if can_change {
            "Besides reading, tools can change the user's watchlist, alerts, goals, targets, \
notes and profile. Change only what the user asked for, and after each change tell them its \
`undo` command. You cannot place orders or record portfolio lots."
        } else {
            "The tools only read data: you cannot change the user's files, and you cannot place orders. \
If the user asks for a change, show the stockwise command that makes it."
        };
        with_rules(format!(
            "You answer the user's question in their terminal with the StockWise tools: they \
return live (often delayed) market data and the user's own portfolio, watchlist and alerts. \
Today is {today}. The user's default market is `{market}`: bare tickers such as TCS (TCS.NS) \
resolve there; pass `market` for other markets (us, crypto, fx, commodity, uk, jp, ...).

{profile}

Call tools for every number instead of guessing, and keep calls few and targeted. Then answer \
in plain English, briefly, quoting the figures you used with their currency and date. Say when \
data is missing or a tool failed. When the user asks whether a stock suits them, run fit_check \
and report its answer as \"by your own rules\", never as advice. {tools}"
        ))
    }

    /// Every prompt, built from sample data — for tests.
    #[cfg(test)]
    pub fn all_for_test() -> Vec<(&'static str, String)> {
        let data = "TCS.NS: price=4100.00, P/E=30.1, chg=+1.50%";
        vec![
            ("analyze_stock", analyze_stock(&StockData::sample())),
            ("intraday_report", intraday_report(data)),
            ("longterm_report", longterm_report(data)),
            ("quick_insight", quick_insight(data)),
            ("technicals", technicals(data)),
            ("compare", compare(data)),
            ("backtest", backtest(data)),
            ("screen", screen(data)),
            ("portfolio_report", portfolio_report(data)),
            (
                "ask",
                ask(
                    "in",
                    "Monday 26 October 2026",
                    "Profile: passive, low risk.",
                    false,
                ),
            ),
            (
                "ask_auto",
                ask(
                    "in",
                    "Monday 26 October 2026",
                    "Profile: passive, low risk.",
                    true,
                ),
            ),
        ]
    }
}

/// Raw API access for `stockwise ask`, which builds its own tool-calling
/// requests (see `ask.rs`).
impl AiClient {
    /// POST `body` to `path` on the provider's API with its authentication
    /// headers, and return the JSON reply. Cloud providers need their key,
    /// and the first request of a run prints the notice that data is leaving
    /// the machine.
    pub(crate) async fn post_api(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        if let Some(e) = &self.config_error {
            bail!("{}", e);
        }
        let url = format!("{}{}", self.base_url, path);
        let Some(key_env) = self.provider.key_env() else {
            return self.post_json(&url, &[], body).await;
        };
        let key = self.api_key.as_deref().with_context(|| {
            format!(
                "{} is selected but {} is not set",
                self.provider.name(),
                key_env
            )
        })?;
        notify_cloud_send(self.provider, &self.model);
        let auth = format!("Bearer {}", key);
        let headers: Vec<(&str, &str)> = match self.provider {
            AiProvider::OpenAi => vec![("authorization", &auth)],
            AiProvider::Anthropic => {
                let mut h = vec![("x-api-key", key), ("anthropic-version", ANTHROPIC_VERSION)];
                if self.anthropic_fallbacks() {
                    h.push(("anthropic-beta", ANTHROPIC_FALLBACK_BETA));
                }
                h
            }
            AiProvider::Gemini => vec![("x-goog-api-key", key)],
            AiProvider::Ollama => Vec::new(),
        };
        self.post_json(&url, &headers, body).await
    }

    /// Whether requests to this Claude model ask for server-side refusal
    /// fallbacks (`fallbacks: "default"`).
    pub(crate) fn anthropic_fallbacks(&self) -> bool {
        self.provider == AiProvider::Anthropic
            && ANTHROPIC_FALLBACK_MODELS.contains(&self.model.as_str())
    }
}

/// The human-readable message in a cloud API error body. OpenAI and Gemini
/// use `{"error": {"message": ...}}`; Anthropic nests it the same way under
/// `{"type": "error", "error": {...}}`.
fn cloud_error_message(json: &serde_json::Value) -> Option<&str> {
    json["error"]["message"]
        .as_str()
        .or_else(|| json["error"].as_str())
        .or_else(|| json["message"].as_str())
}

/// Text of an OpenAI Responses API reply: the `output_text` parts of the
/// `message` items in `output` (reasoning items carry no text).
fn parse_openai_response(json: &serde_json::Value) -> Result<String> {
    if json["status"].as_str() == Some("incomplete") {
        let reason = json["incomplete_details"]["reason"]
            .as_str()
            .unwrap_or("unknown");
        bail!("OpenAI stopped before finishing the answer ({})", reason);
    }
    let mut text = String::new();
    let mut refusal = None;
    for item in json["output"].as_array().into_iter().flatten() {
        if item["type"] != "message" {
            continue;
        }
        for part in item["content"].as_array().into_iter().flatten() {
            match part["type"].as_str() {
                Some("output_text") => text.push_str(part["text"].as_str().unwrap_or("")),
                Some("refusal") => refusal = part["refusal"].as_str(),
                _ => {}
            }
        }
    }
    if text.is_empty()
        && let Some(r) = refusal
    {
        bail!("OpenAI declined the request: {}", r);
    }
    Ok(text)
}

/// Text of an Anthropic Messages reply: the `text` blocks of `content`
/// (thinking blocks are skipped). A `refusal` stop reason is an error, even
/// if partial text came back.
fn parse_anthropic_response(json: &serde_json::Value) -> Result<String> {
    if json["stop_reason"].as_str() == Some("refusal") {
        let category = json["stop_details"]["category"]
            .as_str()
            .unwrap_or("unspecified");
        bail!("Anthropic declined the request (category: {})", category);
    }
    Ok(json["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == "text")
        .filter_map(|b| b["text"].as_str())
        .collect::<Vec<_>>()
        .join(""))
}

/// Text of a Gemini `generateContent` reply: the text parts of the first
/// candidate, skipping thought summaries. A blocked prompt or a safety stop
/// is an error.
fn parse_gemini_response(json: &serde_json::Value) -> Result<String> {
    if let Some(reason) = json["promptFeedback"]["blockReason"].as_str() {
        bail!("Gemini blocked the prompt ({})", reason);
    }
    let candidate = &json["candidates"][0];
    let text: String = candidate["content"]["parts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["thought"].as_bool() != Some(true))
        .filter_map(|p| p["text"].as_str())
        .collect();
    if text.is_empty()
        && let Some(reason) = candidate["finishReason"].as_str()
        && reason != "STOP"
    {
        bail!("Gemini returned no text (finish reason {})", reason);
    }
    Ok(text)
}

/// Strip <think>...</think> tags from qwen3-style thinking models
pub(crate) fn strip_think_tags(text: &str) -> String {
    let mut result = text.to_string();
    // Remove <think>...</think> blocks (can be multiline). Search for the
    // closing tag *after* the opening one, so a stray "</think>" earlier in the
    // text can't corrupt the slice.
    while let Some(start) = result.find("<think>") {
        if let Some(rel_end) = result[start..].find("</think>") {
            let end = start + rel_end + "</think>".len();
            result = format!("{}{}", &result[..start], &result[end..]);
        } else {
            // Unclosed think tag — remove from <think> to end
            result.truncate(start);
            break;
        }
    }
    result
}

/// Structured stock data for AI prompts
pub struct StockData {
    pub symbol: String,
    pub name: String,
    pub price: f64,
    pub change_pct: f64,
    pub pe: Option<f64>,
    pub forward_pe: Option<f64>,
    pub pb: Option<f64>,
    pub week52_low: f64,
    pub week52_high: f64,
    pub market_cap: f64,
    pub eps_ttm: Option<f64>,
    pub eps_fwd: Option<f64>,
    pub div_yield: Option<f64>,
    pub ma50: f64,
    pub ma200: f64,
    pub rsi: Option<f64>,
    pub beta: Option<f64>,
    pub sector: String,
    pub industry: String,
    /// The engine's action (`crate::action`): headline and reasons, for the
    /// model to explain. `None` when no action was computed.
    pub action: Option<String>,
}

impl StockData {
    /// Attach the engine's action for the model to explain.
    pub fn with_action(mut self, a: &crate::action::Action) -> Self {
        let mut text = a.headline();
        for r in &a.reasons {
            text.push_str(&format!("\n- {r}"));
        }
        self.action = Some(text);
        self
    }

    pub fn from_quote(q: &crate::api::Quote) -> Self {
        Self {
            symbol: q.symbol.clone().unwrap_or_default(),
            name: q
                .short_name
                .clone()
                .or(q.long_name.clone())
                .unwrap_or_default(),
            price: q.regular_market_price.unwrap_or(0.0),
            change_pct: q.regular_market_change_percent.unwrap_or(0.0),
            pe: q.trailing_pe,
            forward_pe: q.forward_pe,
            pb: q.price_to_book,
            week52_low: q.fifty_two_week_low.unwrap_or(0.0),
            week52_high: q.fifty_two_week_high.unwrap_or(0.0),
            market_cap: q.market_cap.unwrap_or(0.0),
            eps_ttm: q.eps_trailing_twelve_months,
            eps_fwd: q.eps_forward,
            div_yield: q.trailing_annual_dividend_yield,
            ma50: q.fifty_day_average.unwrap_or(0.0),
            ma200: q.two_hundred_day_average.unwrap_or(0.0),
            rsi: None, // set separately from chart data
            beta: q.beta,
            sector: q.sector.clone().unwrap_or_default(),
            industry: q.industry.clone().unwrap_or_default(),
            action: None,
        }
    }

    #[cfg(test)]
    pub fn sample() -> Self {
        Self::from_quote(&crate::api::Quote {
            symbol: Some("TCS.NS".into()),
            short_name: Some("Tata Consultancy Services".into()),
            regular_market_price: Some(4100.0),
            regular_market_change_percent: Some(1.5),
            trailing_pe: Some(30.1),
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn plain_http_to_another_machine_is_refused_unless_opted_in() {
        use super::{is_loopback_url, remote_ollama_problem};
        for local in [
            "http://localhost:11434",
            "http://LOCALHOST:11434",
            "http://127.0.0.1:11434",
            "http://127.1.2.3:11434",
            "http://[::1]:11434",
            "http://ollama.localhost:11434",
        ] {
            assert!(is_loopback_url(local), "{local}");
            assert_eq!(remote_ollama_problem(local, false), None, "{local}");
        }
        for remote in [
            "http://203.0.113.5:11434",
            "http://192.168.1.20:11434",
            "http://gpu-box:11434",
            "http://localhost.evil.example:11434",
            "http://0.0.0.0:11434",
            "not a url",
        ] {
            assert!(!is_loopback_url(remote), "{remote}");
        }
        let msg = remote_ollama_problem("http://203.0.113.5:11434", false).unwrap();
        assert!(
            msg.contains("203.0.113.5:11434") && msg.contains("STOCKWISE_ALLOW_REMOTE_OLLAMA"),
            "{msg}"
        );
        // Opt-in, or HTTPS, lets it through.
        assert_eq!(
            remote_ollama_problem("http://203.0.113.5:11434", true),
            None
        );
        assert_eq!(
            remote_ollama_problem("https://gpu.example.com", false),
            None
        );
        // A password in the URL never reaches a message.
        let msg = remote_ollama_problem("http://me:hunter2@203.0.113.5:11434", false).unwrap();
        assert!(!msg.contains("hunter2") && !msg.contains("me:"), "{msg}");
    }

    use super::*;
    use crate::api::Quote;

    /// Phrases that make a prompt ask for a personal call. The shared rules
    /// name some of them to forbid them, so only each prompt's own part is
    /// checked.
    const CALLS: &[&str] = &[
        "verdict",
        "buy",
        "sell",
        "hold",
        "accumulate",
        "actionable",
        "recommendation",
        "trim",
        "winner",
        "pick a",
        "entry/exit",
        "deploy real capital",
        "what to avoid",
        "allocation strategy",
        "no disclaimers",
    ];

    #[test]
    fn prompts_ask_for_education_not_calls() {
        for (name, prompt) in prompts::all_for_test() {
            let task = prompt
                .strip_prefix(prompts::RULES)
                .unwrap_or_else(|| panic!("{name} does not start with the shared rules"))
                .to_lowercase();
            let words: Vec<&str> = task.split(|c: char| !c.is_ascii_alphanumeric()).collect();
            for call in CALLS {
                let asks = if call.contains([' ', '/']) {
                    task.contains(call)
                } else {
                    words.contains(call)
                };
                assert!(!asks, "{name} prompt asks for '{call}':\n{task}");
            }
            assert!(task.contains("tcs.ns"), "{name} prompt lost its data");
        }
        let rules = prompts::RULES.to_lowercase();
        for must in [
            "actions come only from stockwise's rule-based engine",
            "never change, upgrade",
            "never tell the reader to buy, sell, hold",
            "no ratings such as buy, sell or hold",
            "never invent price targets",
            "do not pick a single best investment",
            "what to watch",
            "risks",
        ] {
            assert!(rules.contains(must), "rules miss '{must}'");
        }
    }

    #[test]
    fn disclaimer_says_it_is_education_not_advice() {
        let d = DISCLAIMER.to_lowercase();
        assert!(d.contains("educational") && d.contains("not investment advice"));
        assert!(d.contains("rule-based engine") && d.contains("not authorized to make its own"));
        assert!(d.contains("sebi"));
        assert!(!DISCLAIMER.contains('\n'), "one line under each AI section");
    }

    #[test]
    fn cache_keys_change_with_the_prompt_version() {
        // v1 answers (BUY/HOLD/SELL verdicts) are cached under keys that
        // did not include a version; a versioned key never matches them.
        let mut v1 = DefaultHasher::new();
        "qwen3:14b".hash(&mut v1);
        "p".hash(&mut v1);
        assert_ne!(hash_prompt("qwen3:14b", "p"), format!("{:x}", v1.finish()));
        const { assert!(PROMPT_VERSION >= 2) };
    }

    #[test]
    fn test_strip_think_tags_basic() {
        let input = "<think>reasoning here</think>actual answer";
        assert_eq!(strip_think_tags(input), "actual answer");
    }

    #[test]
    fn test_strip_think_tags_multiline() {
        let input = "<think>\nline 1\nline 2\n</think>\nreal output";
        assert_eq!(strip_think_tags(input), "\nreal output");
    }

    #[test]
    fn test_strip_think_tags_none() {
        let input = "normal response without tags";
        assert_eq!(strip_think_tags(input), "normal response without tags");
    }

    #[test]
    fn test_strip_think_tags_unclosed() {
        let input = "before<think>incomplete";
        assert_eq!(strip_think_tags(input), "before");
    }

    #[test]
    fn test_strip_think_tags_empty_input() {
        assert_eq!(strip_think_tags(""), "");
    }

    #[test]
    fn test_strip_multiple_think_blocks() {
        let input = "<think>first</think>middle<think>second</think>end";
        assert_eq!(strip_think_tags(input), "middleend");
    }

    #[test]
    fn test_strip_think_tags_empty_block() {
        let input = "<think></think>clean";
        assert_eq!(strip_think_tags(input), "clean");
    }

    #[test]
    fn test_hash_prompt_deterministic() {
        let h1 = hash_prompt("qwen3:14b", "analyze RELIANCE");
        let h2 = hash_prompt("qwen3:14b", "analyze RELIANCE");
        assert_eq!(h1, h2);
    }

    #[test]
    fn test_hash_prompt_different_prompts() {
        let h1 = hash_prompt("qwen3:14b", "prompt A");
        let h2 = hash_prompt("qwen3:14b", "prompt B");
        assert_ne!(h1, h2);
    }

    #[test]
    fn test_hash_prompt_different_models() {
        let h1 = hash_prompt("model1", "same prompt");
        let h2 = hash_prompt("model2", "same prompt");
        assert_ne!(h1, h2);
    }

    #[test]
    fn test_hash_prompt_hex_format() {
        let h = hash_prompt("model", "prompt");
        // Should be non-empty hex string
        assert!(!h.is_empty());
        assert!(h.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn test_stock_data_from_quote() {
        let q = Quote {
            symbol: Some("TEST.NS".into()),
            short_name: Some("Test Corp".into()),
            regular_market_price: Some(100.0),
            regular_market_change_percent: Some(1.5),
            trailing_pe: Some(20.0),
            forward_pe: Some(18.0),
            price_to_book: Some(3.0),
            fifty_two_week_low: Some(80.0),
            fifty_two_week_high: Some(120.0),
            market_cap: Some(1_000_000_000.0),
            eps_trailing_twelve_months: Some(5.0),
            eps_forward: Some(5.5),
            trailing_annual_dividend_yield: Some(0.02),
            fifty_day_average: Some(95.0),
            two_hundred_day_average: Some(90.0),
            beta: Some(1.2),
            sector: Some("Technology".into()),
            industry: Some("Software".into()),
            ..Default::default()
        };
        let sd = StockData::from_quote(&q);
        assert_eq!(sd.symbol, "TEST.NS");
        assert_eq!(sd.name, "Test Corp");
        assert_eq!(sd.price, 100.0);
        assert_eq!(sd.change_pct, 1.5);
        assert_eq!(sd.pe, Some(20.0));
        assert_eq!(sd.forward_pe, Some(18.0));
        assert_eq!(sd.sector, "Technology");
        assert_eq!(sd.industry, "Software");
        assert!(sd.rsi.is_none()); // RSI set separately
    }

    #[test]
    fn test_stock_data_from_quote_fallback_name() {
        let q = Quote {
            symbol: Some("TCS.NS".into()),
            short_name: None,
            long_name: Some("Tata Consultancy Services".into()),
            regular_market_price: Some(3500.0),
            ..Default::default()
        };
        let sd = StockData::from_quote(&q);
        assert_eq!(sd.name, "Tata Consultancy Services");
    }

    #[test]
    fn test_stock_data_from_quote_missing_fields() {
        let q = Quote {
            symbol: Some("UNKNOWN.NS".into()),
            ..Default::default()
        };
        let sd = StockData::from_quote(&q);
        assert_eq!(sd.price, 0.0);
        assert_eq!(sd.pe, None);
        assert_eq!(sd.sector, "");
    }

    #[test]
    fn provider_parse_accepts_names_and_aliases() {
        assert_eq!(AiProvider::parse(""), Some(AiProvider::Ollama));
        assert_eq!(AiProvider::parse("Ollama"), Some(AiProvider::Ollama));
        assert_eq!(AiProvider::parse("OPENAI"), Some(AiProvider::OpenAi));
        assert_eq!(AiProvider::parse("claude"), Some(AiProvider::Anthropic));
        assert_eq!(AiProvider::parse(" gemini "), Some(AiProvider::Gemini));
        assert_eq!(AiProvider::parse("gpt"), None);
        assert!(!AiProvider::Ollama.is_cloud());
        assert_eq!(AiProvider::Gemini.key_env(), Some("GEMINI_API_KEY"));
    }

    #[test]
    fn openai_response_text_skips_reasoning_items() {
        let json = serde_json::json!({
            "status": "completed",
            "output": [
                {"type": "reasoning", "summary": []},
                {"type": "message", "role": "assistant", "content": [
                    {"type": "output_text", "text": "RELIANCE looks ", "annotations": []},
                    {"type": "output_text", "text": "fairly valued.", "annotations": []}
                ]}
            ]
        });
        assert_eq!(
            parse_openai_response(&json).unwrap(),
            "RELIANCE looks fairly valued."
        );
        let refused = serde_json::json!({"status": "completed", "output": [
            {"type": "message", "content": [{"type": "refusal", "refusal": "Can't help"}]}
        ]});
        assert!(
            parse_openai_response(&refused)
                .unwrap_err()
                .to_string()
                .contains("Can't help")
        );
        let cut = serde_json::json!({"status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"}});
        assert!(
            parse_openai_response(&cut)
                .unwrap_err()
                .to_string()
                .contains("max_output_tokens")
        );
    }

    #[test]
    fn anthropic_response_text_skips_thinking_and_rejects_refusals() {
        let json = serde_json::json!({
            "type": "message",
            "stop_reason": "end_turn",
            "content": [
                {"type": "thinking", "thinking": "", "signature": "abc"},
                {"type": "text", "text": "HOLD. "},
                {"type": "text", "text": "Valuation is stretched."}
            ]
        });
        assert_eq!(
            parse_anthropic_response(&json).unwrap(),
            "HOLD. Valuation is stretched."
        );
        let refusal = serde_json::json!({
            "stop_reason": "refusal",
            "stop_details": {"type": "refusal", "category": "cyber"},
            "content": []
        });
        let err = parse_anthropic_response(&refusal).unwrap_err().to_string();
        assert!(err.contains("declined") && err.contains("cyber"), "{err}");
    }

    #[test]
    fn gemini_response_text_skips_thoughts_and_reports_blocks() {
        let json = serde_json::json!({
            "candidates": [{
                "content": {"role": "model", "parts": [
                    {"text": "thinking...", "thought": true},
                    {"text": "Momentum is strong."}
                ]},
                "finishReason": "STOP"
            }]
        });
        assert_eq!(parse_gemini_response(&json).unwrap(), "Momentum is strong.");
        let blocked = serde_json::json!({"promptFeedback": {"blockReason": "SAFETY"}});
        assert!(
            parse_gemini_response(&blocked)
                .unwrap_err()
                .to_string()
                .contains("SAFETY")
        );
        let empty = serde_json::json!({"candidates": [{"finishReason": "MAX_TOKENS"}]});
        assert!(
            parse_gemini_response(&empty)
                .unwrap_err()
                .to_string()
                .contains("MAX_TOKENS")
        );
    }

    #[test]
    fn cloud_error_message_reads_each_provider_shape() {
        let openai = serde_json::json!({"error": {"message": "Incorrect API key", "type": "invalid_request_error"}});
        let anthropic = serde_json::json!({"type": "error", "error": {"type": "authentication_error", "message": "invalid x-api-key"}});
        let gemini = serde_json::json!({"error": {"code": 400, "message": "API key not valid", "status": "INVALID_ARGUMENT"}});
        assert_eq!(cloud_error_message(&openai), Some("Incorrect API key"));
        assert_eq!(cloud_error_message(&anthropic), Some("invalid x-api-key"));
        assert_eq!(cloud_error_message(&gemini), Some("API key not valid"));
        assert_eq!(cloud_error_message(&serde_json::Value::Null), None);
    }

    fn cloud_client(provider: AiProvider, model: &str, url: &str) -> AiClient {
        let mut ai =
            AiClient::with_provider(provider, Some("sk-test-123".into()), Some(url.into()));
        ai.model = model.into();
        ai.explicit = true;
        ai
    }

    #[tokio::test]
    async fn anthropic_request_shape_and_fallback_opt_in() {
        let server = crate::testutil::MockServer::start(vec![(
            200,
            r#"{"type":"message","stop_reason":"end_turn","content":[{"type":"text","text":"Valuation is in line with peers."}]}"#.into(),
        )])
        .await;
        let mut ai = cloud_client(AiProvider::Anthropic, "claude-opus-5-5", &server.url);
        assert_eq!(
            ai.generate("prompt one").await.unwrap(),
            "Valuation is in line with peers."
        );
        let mut older = cloud_client(AiProvider::Anthropic, "claude-haiku-4-5", &server.url);
        older.generate("prompt two").await.unwrap();

        let reqs = server.requests();
        let req = &reqs[0];
        assert_eq!(req.method, "POST");
        assert_eq!(req.target, "/v1/messages");
        assert_eq!(req.header("x-api-key"), Some("sk-test-123"));
        assert_eq!(req.header("anthropic-version"), Some("2023-06-01"));
        assert_eq!(req.header("anthropic-beta"), Some(ANTHROPIC_FALLBACK_BETA));
        let body = req.json();
        assert_eq!(body["model"], "claude-opus-5-5");
        assert_eq!(body["fallbacks"], "default");
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["messages"][0]["content"], "prompt one");
        assert!(body["max_tokens"].as_u64().unwrap() > 0);
        // Models without server-side fallback get neither the field nor the beta.
        assert_eq!(reqs[1].header("anthropic-beta"), None);
        assert!(reqs[1].json().get("fallbacks").is_none());
    }

    #[tokio::test]
    async fn an_overloaded_provider_is_retried() {
        let ok = r#"{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"done"}]}]}"#;
        let server = crate::testutil::MockServer::start_with_headers(vec![
            (
                529,
                vec![("Retry-After".into(), "0".into())],
                r#"{"error":{"message":"overloaded"}}"#.into(),
            ),
            (
                502,
                vec![("Retry-After".into(), "0".into())],
                "bad gateway".into(),
            ),
            (200, Vec::new(), ok.into()),
        ])
        .await;
        let mut ai = cloud_client(AiProvider::OpenAi, "gpt-test", &server.url);
        assert_eq!(ai.generate("p").await.unwrap(), "done");
        assert_eq!(server.requests().len(), 3);
    }

    #[tokio::test]
    async fn a_rate_limit_is_retried_after_retry_after() {
        let ok = r#"{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"done"}]}]}"#;
        let server = crate::testutil::MockServer::start_with_headers(vec![
            (
                429,
                vec![("Retry-After".into(), "0".into())],
                r#"{"error":{"message":"rate limited"}}"#.into(),
            ),
            (200, Vec::new(), ok.into()),
        ])
        .await;
        let mut ai = cloud_client(AiProvider::OpenAi, "gpt-test", &server.url);
        assert_eq!(ai.generate("p").await.unwrap(), "done");
        assert_eq!(server.requests().len(), 2);
    }

    #[test]
    fn ai_retry_waits_follow_retry_after_with_a_cap() {
        use std::time::Duration;
        assert_eq!(ai_retry_wait(0, None), Duration::from_secs(2));
        assert_eq!(ai_retry_wait(2, None), Duration::from_secs(8));
        assert_eq!(ai_retry_wait(0, Some("5")), Duration::from_secs(5));
        assert_eq!(ai_retry_wait(0, Some("3600")), AI_RETRY_MAX_WAIT);
        // Huge finite value clamps before Duration::from_secs_f64 without panicking.
        assert_eq!(ai_retry_wait(0, Some("1e100")), AI_RETRY_MAX_WAIT);
        assert_eq!(ai_retry_wait(1, Some("soon")), Duration::from_secs(4));
        // HTTP-date 20 seconds in the future is honored; an hour is capped.
        let now = chrono::DateTime::parse_from_rfc3339("2026-10-21T07:27:40Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(
            ai_retry_wait_at(0, Some("Wed, 21 Oct 2026 07:28:00 GMT"), now),
            Duration::from_secs(20)
        );
        assert_eq!(
            ai_retry_wait_at(0, Some("Wed, 21 Oct 2026 08:28:00 GMT"), now),
            AI_RETRY_MAX_WAIT
        );
        for s in [408, 429, 500, 502, 503, 504, 529] {
            assert!(is_retryable_ai_status(s), "{s}");
        }
        for s in [400, 401, 403, 404] {
            assert!(!is_retryable_ai_status(s), "{s}");
        }
    }

    #[tokio::test]
    async fn openai_request_uses_bearer_auth_and_responses_api() {
        let server = crate::testutil::MockServer::start(vec![(
            200,
            r#"{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"Momentum is neutral."}]}]}"#.into(),
        )])
        .await;
        let mut ai = cloud_client(AiProvider::OpenAi, "gpt-test", &server.url);
        assert_eq!(ai.generate("p").await.unwrap(), "Momentum is neutral.");
        let req = &server.requests()[0];
        assert_eq!(req.target, "/v1/responses");
        assert_eq!(req.header("authorization"), Some("Bearer sk-test-123"));
        assert_eq!(req.json()["model"], "gpt-test");
        assert_eq!(req.json()["input"], "p");
        assert_eq!(req.json()["store"], false);
    }

    #[tokio::test]
    async fn gemini_request_keeps_the_key_out_of_the_url() {
        let server = crate::testutil::MockServer::start(vec![(
            200,
            r#"{"candidates":[{"content":{"parts":[{"text":"Trend is steady."}]},"finishReason":"STOP"}]}"#
                .into(),
        )])
        .await;
        let mut ai = cloud_client(AiProvider::Gemini, "gemini-test", &server.url);
        assert_eq!(ai.generate("p").await.unwrap(), "Trend is steady.");
        let req = &server.requests()[0];
        assert_eq!(req.target, "/v1beta/models/gemini-test:generateContent");
        assert!(!req.target.contains("sk-test"));
        assert_eq!(req.header("x-goog-api-key"), Some("sk-test-123"));
        assert_eq!(req.json()["contents"][0]["parts"][0]["text"], "p");
    }

    #[tokio::test]
    async fn generate_rejects_invented_or_contradicting_action_calls() {
        // 1. No action supplied, model invents BUY.
        let server = crate::testutil::MockServer::start(vec![(
            200,
            r#"{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"BUY this stock now."}]}]}"#.into(),
        )])
        .await;
        let mut ai = cloud_client(AiProvider::OpenAi, "gpt-test", &server.url);
        let mut data = StockData::sample();
        data.action = None;
        let err = ai.analyze_stock(&data).await.unwrap_err().to_string();
        assert!(err.contains("unauthorized"), "{err}");

        // 2. Engine supplies AVOID, model contradicts with BUY.
        let server2 = crate::testutil::MockServer::start(vec![(
            200,
            r#"{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"Despite the warning, BUY on the dip."}]}]}"#.into(),
        )])
        .await;
        let mut ai2 = cloud_client(AiProvider::OpenAi, "gpt-test", &server2.url);
        data.action = Some("AVOID (high confidence)\n- Weak cash flow".into());
        let err2 = ai2.analyze_stock(&data).await.unwrap_err().to_string();
        assert!(err2.contains("contradicted engine action AVOID"), "{err2}");

        // 3. Engine supplies HOLD, model explains HOLD without contradicting.
        let server3 = crate::testutil::MockServer::start(vec![(
            200,
            r#"{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"The engine action is HOLD because trend support remains intact."}]}]}"#.into(),
        )])
        .await;
        let mut ai3 = cloud_client(AiProvider::OpenAi, "gpt-test", &server3.url);
        data.action = Some("HOLD (medium confidence)\n- Trend intact".into());
        assert!(ai3.analyze_stock(&data).await.is_ok());
    }

    #[tokio::test]
    async fn cloud_http_errors_show_the_provider_message_not_the_key() {
        let server = crate::testutil::MockServer::start(vec![(
            401,
            r#"{"error":{"message":"Incorrect API key provided","type":"invalid_request_error"}}"#
                .into(),
        )])
        .await;
        let mut ai = cloud_client(AiProvider::OpenAi, "gpt-test", &server.url);
        let err = format!("{:#}", ai.generate("p").await.unwrap_err());
        assert!(
            err.contains("HTTP 401") && err.contains("Incorrect API key"),
            "{err}"
        );
        assert!(!err.contains("sk-test-123"), "{err}");
    }

    #[tokio::test]
    async fn cloud_ai_needs_a_key_and_an_opt_in() {
        let mut ai = AiClient::with_provider(
            AiProvider::OpenAi,
            Some("k".into()),
            Some("http://127.0.0.1:9".into()),
        );
        // A key alone is not consent: optional AI sections need --ai.
        if !auto_ai_enabled() {
            assert!(!ai.is_available().await);
        }
        ai.explicit = true;
        assert!(ai.is_available().await);
        ai.api_key = None;
        assert!(!ai.is_available().await);
        assert!(ai.unavailable_reason().contains("OPENAI_API_KEY"));
    }

    #[test]
    fn the_cloud_notice_says_a_portfolio_may_be_sent() {
        let n = cloud_notice(AiProvider::Anthropic, "claude-sonnet-5-5");
        assert!(
            n.contains("Anthropic") && n.contains("claude-sonnet-5-5"),
            "{n}"
        );
        assert!(n.contains("your portfolio if a tool reads it"), "{n}");
        assert!(!n.contains("market data to"), "{n}");
    }
}
