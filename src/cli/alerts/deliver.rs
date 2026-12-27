//! Where a message goes and what it looks like there. Nothing here goes through a shell, and an
//! address is a secret: it is never printed, and neither is an error that may quote it.

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use std::process::Stdio;
use std::time::Duration;
use stockwise_bus::{Kind, Notice};
use stockwise_venues::Secret;

const TITLE: &str = "StockWise alert";
const PAGERDUTY: &str = "https://events.pagerduty.com/v2/enqueue";
/// No message is longer than this, however long the text from outside was.
const MAX_CHARS: usize = 600;
/// One about changed signals names up to 100 shares. Discord takes 2,000 characters, and some of
/// these become two.
pub(crate) const MAX_NEWS_CHARS: usize = 1_600;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Target {
    Desktop,
    Webhook,
    Slack,
    Discord,
    Telegram,
    PagerDuty,
}

impl Target {
    pub(crate) const ALL: [Self; 6] = [
        Self::Desktop,
        Self::Webhook,
        Self::Slack,
        Self::Discord,
        Self::Telegram,
        Self::PagerDuty,
    ];
    pub(crate) const NAMES: [&str; 6] = [
        "desktop",
        "webhook",
        "slack",
        "discord",
        "telegram",
        "pagerduty",
    ];

    pub(crate) fn name(self) -> &'static str {
        Self::NAMES[self as usize]
    }

    pub(crate) fn parse(name: &str) -> Result<Self, String> {
        let found = Self::ALL.into_iter().find(|t| t.name() == name);
        found.ok_or_else(|| {
            format!(
                "cannot notify by `{name}`; use one of {}",
                Self::NAMES.join(", ")
            )
        })
    }

    /// PagerDuty wakes people, so fills, cancellations, signals, one symbol without prices and a day
    /// that is gone do not go there.
    pub(crate) fn wants(self, kind: Kind) -> bool {
        let routine = matches!(
            kind,
            Kind::OrderFilled
                | Kind::OrderPartlyFilled
                | Kind::OrderCancelled
                | Kind::SymbolLost
                | Kind::SymbolBack
                | Kind::RunMissed
                | Kind::SignalsChanged
        );
        !(self == Self::PagerDuty && routine)
    }
}

/// A target that is ready to be sent to.
#[derive(Debug, Clone)]
pub(crate) enum Address {
    Desktop,
    Webhook(Secret),
    Slack(Secret),
    Discord(Secret),
    Telegram { url: Secret, chat: Secret },
    PagerDuty { url: Secret, key: Secret },
}

/// Whether `url` leads to this computer.
fn is_local(url: &reqwest::Url) -> bool {
    matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

/// `https`, or `http` to this computer only.
fn allowed_url(url: &str) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(url.trim()).ok()?;
    (url.scheme() == "https" || url.scheme() == "http" && is_local(&url)).then_some(url)
}

/// What was saved for `target`, checked. The error never quotes it.
pub(crate) fn address(target: Target, saved: &str) -> Result<Address, String> {
    let name = target.name();
    let not_a_url =
        || format!("the {name} address must be an https:// URL (http:// only for localhost)");
    let url = || allowed_url(saved).ok_or_else(not_a_url);
    let secret = |url: &reqwest::Url| Secret::new(url.as_str());
    let query = |url: &reqwest::Url, key: &str| {
        let found = url.query_pairs().find(|(k, _)| k == key);
        found.map(|(_, v)| v.into_owned()).filter(|v| !v.is_empty())
    };
    Ok(match target {
        Target::Desktop => Address::Desktop,
        Target::Webhook => Address::Webhook(secret(&url()?)),
        Target::Slack => Address::Slack(secret(&url()?)),
        Target::Discord => Address::Discord(secret(&url()?)),
        Target::Telegram => {
            let mut url = url()?;
            let chat = query(&url, "chat_id").ok_or(
                "the telegram address must end in ?chat_id=…: \
                 https://api.telegram.org/bot<token>/sendMessage?chat_id=<chat>",
            )?;
            url.set_query(None);
            Address::Telegram {
                url: secret(&url),
                chat: Secret::new(chat),
            }
        }
        Target::PagerDuty => {
            let saved = saved.trim();
            let (url, key) = if saved.contains("://") {
                let mut url = url()?;
                let key = query(&url, "routing_key")
                    .ok_or("a pagerduty address needs ?routing_key=…, or save only the key")?;
                url.set_query(None);
                (secret(&url), key)
            } else if !saved.is_empty() && saved.chars().all(|c| c.is_ascii_alphanumeric()) {
                (Secret::new(PAGERDUTY), saved.to_string())
            } else {
                return Err("the pagerduty routing key is letters and digits only".into());
            };
            Address::PagerDuty {
                url,
                key: Secret::new(key),
            }
        }
    })
}

/// One line, of a bounded length, that mentions nobody: symbols and errors come from outside.
pub(crate) fn clean(text: &str) -> String {
    clean_to(MAX_CHARS, text)
}

/// The message of `notice`, cleaned.
fn message(notice: &Notice) -> String {
    let most = if notice.kind == Kind::SignalsChanged {
        MAX_NEWS_CHARS
    } else {
        MAX_CHARS
    };
    clean_to(most, &notice.message)
}

fn clean_to(most: usize, text: &str) -> String {
    let mut out = String::new();
    for (n, c) in text.chars().enumerate() {
        if n == most {
            out.push('…');
            break;
        }
        match c {
            '@' => out.push_str("@\u{200b}"),
            // Also the characters that reorder or hide text.
            c if c.is_control()
                || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}') =>
            {
                out.push(' ');
            }
            c => out.push(c),
        }
    }
    out
}

/// Slack reads `<…>` as links and mentions.
fn slack_text(cleaned: &str) -> String {
    cleaned
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn discord_text(cleaned: &str) -> String {
    let mut out = String::new();
    for c in cleaned.chars() {
        if matches!(
            c,
            '\\' | '*' | '_' | '~' | '`' | '|' | '>' | '[' | ']' | '<'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// What makes a blocked order the same as an earlier one. The kill switch and the daily loss stop
/// every symbol alike.
pub(super) fn blocked(notice: &Notice) -> String {
    match notice.field("rule").unwrap_or_default() {
        rule @ ("kill switch" | "today's loss") => format!("blocked-{rule}"),
        rule => format!("blocked-{}-{rule}", clean(&notice.subject)),
    }
}

/// A chat message sent this long after what it tells says when that was.
const LATE: Duration = Duration::from_secs(60);

/// The words to add to a late message.
fn late(notice: &Notice) -> String {
    if notice.at.elapsed().unwrap_or_default() < LATE {
        return String::new();
    }
    let at = DateTime::<Utc>::from(notice.at);
    format!(" (happened {} UTC)", at.format("%Y-%m-%d %H:%M"))
}

/// The parts of `notice` as an object.
fn details(notice: &Notice) -> serde_json::Map<String, Value> {
    let mut out = serde_json::Map::new();
    out.insert("subject".into(), clean(&notice.subject).into());
    for (name, value) in &notice.fields {
        let value = match value {
            Value::String(text) => clean(text).into(),
            other => other.clone(),
        };
        out.insert((*name).into(), value);
    }
    out
}

/// What is posted to `address`. `id` is the same when a delivery is tried again.
pub(crate) fn body(address: &Address, notice: &Notice, id: &str) -> Value {
    let message = &message(notice);
    let late = late(notice);
    let at = DateTime::<Utc>::from(notice.at).to_rfc3339_opts(SecondsFormat::Secs, true);
    let nobody = json!({ "parse": [] });
    match address {
        Address::Desktop => Value::Null,
        Address::Webhook(_) => {
            let mut body = details(notice);
            // A price alert already has the time of its price.
            body.entry("time").or_insert_with(|| at.into());
            body.insert("event".into(), notice.kind.name().into());
            body.insert("id".into(), id.into());
            body.insert("message".into(), message.as_str().into());
            // Slack reads `text` and Discord `content`, for those who point this at them.
            body.insert("text".into(), (slack_text(message) + &late).into());
            body.insert("content".into(), (discord_text(message) + &late).into());
            body.insert("allowed_mentions".into(), nobody);
            body.into()
        }
        Address::Slack(_) => json!({ "text": slack_text(message) + &late }),
        Address::Discord(_) => {
            json!({ "content": discord_text(message) + &late, "allowed_mentions": nobody })
        }
        // No `parse_mode`: the text is shown as it is.
        Address::Telegram { chat, .. } => {
            json!({ "chat_id": chat.expose(), "text": message.clone() + &late })
        }
        Address::PagerDuty { key, .. } => {
            let (action, dedup) = match notice.kind {
                Kind::ConnectionLost | Kind::ConnectionBack => (
                    if notice.kind == Kind::ConnectionBack {
                        "resolve"
                    } else {
                        "trigger"
                    },
                    format!("stockwise-connection-{}", clean(&notice.subject)),
                ),
                // Every command that finds the day's loss reached adds to one incident.
                Kind::DailyLoss => (
                    "trigger",
                    format!(
                        "stockwise-daily-{}-{}",
                        clean(&notice.subject),
                        notice.field("day").unwrap_or_default()
                    ),
                ),
                // A strategy that keeps trying adds to one incident.
                Kind::OrderBlocked => ("trigger", format!("stockwise-{}", blocked(notice))),
                _ => ("trigger", format!("stockwise-{id}")),
            };
            let severity = match notice.kind {
                Kind::DailyLoss | Kind::KillSwitch => "critical",
                Kind::Test | Kind::Alert => "info",
                _ => "warning",
            };
            json!({
                "routing_key": key.expose(),
                "event_action": action,
                "dedup_key": dedup,
                "payload": {
                    "summary": message,
                    "timestamp": at,
                    "source": "stockwise",
                    "severity": severity,
                    "custom_details": details(notice),
                },
            })
        }
    }
}

/// The system's own notifier, with the text as separate arguments.
pub(super) fn desktop_command(os: &str, body: &str) -> Option<(&'static str, Vec<String>)> {
    let owned = |args: &[&str]| args.iter().map(ToString::to_string).collect();
    match os {
        "macos" => Some((
            "osascript",
            owned(&[
                "-e",
                "on run argv",
                "-e",
                "display notification (item 2 of argv) with title (item 1 of argv)",
                "-e",
                "end run",
                TITLE,
                body,
            ]),
        )),
        "linux" => Some(("notify-send", owned(&["--", TITLE, body]))),
        _ => None,
    }
}

async fn notify_desktop(body: String) -> Result<(), String> {
    let os = std::env::consts::OS;
    let Some((program, args)) = desktop_command(os, &body) else {
        return Err(format!("desktop notifications are not supported on {os}"));
    };
    let run = tokio::process::Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status();
    match tokio::time::timeout(Duration::from_secs(5), run).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => Err(format!("{program} failed ({status})")),
        Ok(Err(err)) => Err(format!("could not run {program}: {}", err.kind())),
        Err(_) => Err(format!("{program} did not finish")),
    }
}

/// The wait before a second try when the target names none.
const PAUSE: Duration = Duration::from_secs(1);
/// A target that asks for a longer wait than this is not tried again.
const LONGEST_WAIT: Duration = Duration::from_secs(5);

/// Why a message did not arrive.
#[derive(Debug)]
pub(crate) struct Failure {
    /// Fit to print: it never quotes the address.
    pub(crate) why: String,
    /// The target may take the same message later: it was out of reach, busy or broken.
    pub(crate) passing: bool,
}

/// POST with no redirects and a 5 s limit, tried once more after a wait when it cannot have been
/// taken, or when `tells_repeats`: the receiver sees from the id that it is the same message.
pub(super) async fn post(url: &str, body: &Value, tells_repeats: bool) -> Result<(), Failure> {
    let build = if reqwest::Url::parse(url).is_ok_and(|url| is_local(&url)) {
        stockwise_venues::build_local_http_client
    } else {
        stockwise_venues::build_http_client
    };
    let client = build(5).map_err(|_| Failure {
        why: "no HTTP client".into(),
        passing: false,
    })?;
    let mut again = true;
    loop {
        let (why, passing, wait) = match client.post(url).json(body).send().await {
            Ok(response) if response.status().is_success() => return Ok(()),
            Ok(response) => {
                let status = response.status().as_u16();
                let asked = response.headers().get(reqwest::header::RETRY_AFTER);
                let asked = asked.and_then(|v| v.to_str().ok()?.trim().parse().ok());
                // 429 and 503 say "not now"; after another 5xx it may have been taken.
                let safe = matches!(status, 429 | 503) || tells_repeats && status >= 500;
                let wait = asked.map_or(PAUSE, Duration::from_secs);
                (
                    format!("the server answered {status}"),
                    matches!(status, 408 | 429 | 500..),
                    safe.then_some(wait),
                )
            }
            Err(err) if err.is_connect() => ("could not connect".into(), true, Some(PAUSE)),
            Err(err) if err.is_timeout() => ("no answer within 5 s".into(), true, None),
            Err(_) => ("the request failed".into(), true, None),
        };
        match wait.filter(|wait| again && *wait <= LONGEST_WAIT) {
            Some(wait) => tokio::time::sleep(wait).await,
            None => return Err(Failure { why, passing }),
        }
        again = false;
    }
}

pub(crate) async fn deliver(address: &Address, notice: &Notice, id: &str) -> Result<(), Failure> {
    let url = match address {
        Address::Desktop => {
            let shown = notify_desktop(message(notice) + &late(notice)).await;
            return shown.map_err(|why| Failure {
                why,
                passing: false,
            });
        }
        Address::Webhook(url) | Address::Slack(url) | Address::Discord(url) => url,
        Address::Telegram { url, .. } | Address::PagerDuty { url, .. } => url,
    };
    let tells_repeats = matches!(address, Address::Webhook(_) | Address::PagerDuty { .. });
    post(url.expose(), &body(address, notice, id), tells_repeats).await
}
