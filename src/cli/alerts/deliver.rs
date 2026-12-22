//! Desktop and webhook delivery. Nothing here goes through a shell, and the webhook
//! URL is a secret: it is never printed, and neither is an error that may quote it.

use super::Event;
use crate::cli::error::bail_invalid;
use anyhow::Result;
use std::process::Stdio;
use std::time::Duration;
use tokio::task::JoinSet;

const TITLE: &str = "StockWise alert";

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
    match tokio::time::timeout(Duration::from_secs(10), run).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => Err(format!("{program} failed ({status})")),
        Ok(Err(err)) => Err(format!("could not run {program}: {}", err.kind())),
        Err(_) => Err(format!("{program} did not finish")),
    }
}

/// `https`, or `http` to this computer only.
fn url_is_allowed(url: &str) -> bool {
    let Ok(client) = stockwise_venues::build_http_client(5) else {
        return false;
    };
    let Ok(request) = client.post(url).build() else {
        return false;
    };
    let url = request.url();
    match url.scheme() {
        "https" => true,
        "http" => matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")),
        _ => false,
    }
}

/// POST with no redirects and a 5 s limit, trying once more if that could help.
pub(super) async fn post(url: &str, body: &serde_json::Value) -> Result<(), String> {
    let client = stockwise_venues::build_http_client(5).map_err(|_| "no HTTP client")?;
    let mut failure = String::new();
    for _ in 0..2 {
        match client.post(url).json(body).send().await {
            Ok(response) if response.status().is_success() => return Ok(()),
            Ok(response) => {
                let status = response.status();
                failure = format!("the server answered {}", status.as_u16());
                if !status.is_server_error() && status.as_u16() != 429 {
                    break;
                }
            }
            Err(err) if err.is_timeout() => failure = "no answer within 5 s".into(),
            Err(err) if err.is_connect() => failure = "could not connect".into(),
            Err(_) => failure = "the request failed".into(),
        }
    }
    Err(failure)
}

/// Discord reads `content`, Slack reads `text`.
fn body(event: &Event) -> serde_json::Value {
    let mut body = event.json.clone();
    body["text"] = event.message.clone().into();
    body["content"] = event.message.clone().into();
    body
}

#[derive(Debug, Clone, Copy)]
enum Kind {
    Desktop,
    Webhook,
}

pub(super) struct Delivery {
    webhook: Option<String>,
    running: JoinSet<(Kind, Result<(), String>)>,
    warned: [bool; 2],
}

impl Delivery {
    pub(super) fn new(webhook: Option<&str>, wanted: bool) -> Result<Self> {
        if wanted {
            let Some(url) = webhook else {
                bail_invalid!(
                    "an alert asks for a webhook but none is set; set STOCKWISE_ALERT_WEBHOOK \
                     or `alert_webhook` in stockwise.toml"
                );
            };
            if !url_is_allowed(url) {
                bail_invalid!(
                    "the alert webhook must be an https:// URL (http:// only for localhost)"
                );
            }
        }
        Ok(Self {
            webhook: webhook.map(str::to_string),
            running: JoinSet::new(),
            warned: [false; 2],
        })
    }

    /// Start the deliveries without holding up the stream.
    pub(super) fn send(&mut self, event: &Event) {
        if event.desktop {
            let message = event.message.clone();
            self.running
                .spawn(async { (Kind::Desktop, notify_desktop(message).await) });
        }
        if let (true, Some(url)) = (event.webhook, self.webhook.clone()) {
            let body = body(event);
            self.running
                .spawn(async move { (Kind::Webhook, post(&url, &body).await) });
        }
    }

    fn warn(&mut self, kind: Kind, why: &str) {
        if !std::mem::replace(&mut self.warned[kind as usize], true) {
            let name = match kind {
                Kind::Desktop => "desktop",
                Kind::Webhook => "webhook",
            };
            eprintln!("warning: alert {name} delivery failed: {why} (said once)");
        }
    }

    pub(super) fn reap(&mut self) {
        while let Some(done) = self.running.try_join_next() {
            if let Ok((kind, Err(why))) = done {
                self.warn(kind, &why);
            }
        }
    }

    pub(super) async fn finish(&mut self) {
        let wait = async {
            while let Some(done) = self.running.join_next().await {
                if let Ok((kind, Err(why))) = done {
                    self.warn(kind, &why);
                }
            }
        };
        // Two 5 s attempts and a little room.
        let _ = tokio::time::timeout(Duration::from_secs(11), wait).await;
    }
}
