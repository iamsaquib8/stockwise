//! `venue login openalgo` and `venue test openalgo`: the server address comes from the settings
//! file, the API key from the keyring.

use super::error::{bail_invalid, bail_rejected};
use super::{CommandStatus, OutputFormat};
use anyhow::{Context, Result};
use serde_json::Value;
use std::path::Path;
use stockwise_types::InstrumentId;
use stockwise_venues::{
    ExecutionVenue, OpenAlgoCredentials, OpenAlgoOrderStatus, OpenAlgoVenue, OsKeyring,
    SecretBackend, load_credentials, openalgo_server_url,
};

/// Quoted by the test: listed on NSE for decades.
const PROBE: &str = "NSE:RELIANCE";

fn settings_url(config: Option<&Path>) -> Result<String> {
    let Some(url) = super::load_config(config)?.openalgo_url else {
        bail_invalid!(
            "add your OpenAlgo server to stockwise.toml:\n\n[brokers.openalgo]\nurl = \
             \"http://127.0.0.1:5000\""
        );
    };
    Ok(openalgo_server_url(&url)?)
}

/// The address the key will be saved for, shown before the key is asked for.
pub(super) fn announce_url(config: Option<&Path>, format: OutputFormat) -> Result<String> {
    let url = settings_url(config)?;
    let notice = format!("The API key will be sent only to {url}");
    // With `--json`, stderr carries only the error object.
    if format == OutputFormat::Json {
        println!("{notice}");
    } else {
        eprintln!("{notice}");
    }
    Ok(url)
}

/// `credentials` with the server's address added, so that the key is only ever sent there.
pub(super) fn pin_url(url: &str, credentials: &str) -> Result<String> {
    // The parse error of a typed value would repeat a key pasted on its own.
    let Ok(Value::Object(mut blob)) = serde_json::from_str(credentials) else {
        bail_invalid!("credentials must be a JSON object such as {{\"api_key\": \"...\"}}");
    };
    blob.insert("url".to_string(), url.into());
    Ok(Value::Object(blob).to_string())
}

/// The saved login, unless the settings file now names another server.
pub(super) fn saved_login(url: &str, backend: &dyn SecretBackend) -> Result<OpenAlgoVenue> {
    let creds: OpenAlgoCredentials = load_credentials("openalgo", backend)?;
    let pinned = openalgo_server_url(&creds.url)?;
    if pinned != url {
        bail_rejected!(
            "the settings file names {url}, but the API key was saved for {pinned}. If the new \
             address is yours, run `stockwise venue login openalgo` again"
        );
    }
    Ok(OpenAlgoVenue::new(creds)?)
}

/// Every read the adapter has, as `(mode, summary)`. Sends no order.
async fn probe(venue: &OpenAlgoVenue) -> Result<(&'static str, String)> {
    let broker = venue.broker().await.context("ping")?;
    let mode = if venue.analyzer_mode().await.context("analyzer status")? {
        "analyze"
    } else {
        "live"
    };
    let balances = venue.balances().await.context("funds")?;
    let holdings = venue.holdings().await.context("holdings")?;
    let positions = venue.position_book().await.context("position book")?;
    let orders = venue.order_book().await.context("order book")?;
    let (quote, _) = venue
        .quote(&PROBE.parse::<InstrumentId>()?)
        .await
        .context("quote")?;
    let open = positions.iter().filter(|p| !p.qty.is_zero()).count();
    let working = orders
        .iter()
        .filter(|o| {
            matches!(
                o.status,
                OpenAlgoOrderStatus::Open | OpenAlgoOrderStatus::TriggerPending
            )
        })
        .count();
    let detail = format!(
        "authenticated `openalgo`: broker {broker}, {mode} mode; {} balance row(s), {} \
         holding(s), {open} open position(s), {} order(s) today, {working} working; {PROBE} {}",
        balances.len(),
        holdings.len(),
        orders.len(),
        quote.last.as_decimal()
    );
    Ok((mode, detail))
}

/// `stockwise venue test openalgo`.
pub(super) async fn test(config: Option<&Path>, format: OutputFormat) -> Result<()> {
    let url = settings_url(config)?;
    let result = match saved_login(&url, &OsKeyring) {
        Ok(venue) => probe(&venue).await,
        Err(e) => Err(e),
    };
    report(result, format)
}

fn report(result: Result<(&str, String)>, format: OutputFormat) -> Result<()> {
    let (mode, detail, failure) = match result {
        Ok((mode, detail)) => (mode, detail, None),
        Err(e) => ("unknown", format!("{e:#}"), Some(e)),
    };
    let status = CommandStatus {
        command: "venue",
        status: if failure.is_none() { "ok" } else { "error" },
        mode: mode.to_string(),
        detail,
        symbols: vec![],
    };
    super::emit_status(format, &status)?;
    match failure {
        // The cause keeps its type, and so its `--json` error code.
        Some(e) => Err(e.context("venue test failed for `openalgo`")),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stockwise_venues::{MemoryKeyring, VenueError, venue_account_key};

    fn settings(name: &str, text: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "stockwise-openalgo-{name}-{}.toml",
            std::process::id()
        ));
        std::fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn login_saves_the_address_of_the_settings_file_with_the_key() {
        let file = settings(
            "pin",
            "[brokers.openalgo]\nurl = \"http://127.0.0.1:5000/\"\n",
        );
        let url = announce_url(Some(&file), OutputFormat::Human).unwrap();
        // An address pasted with the key does not replace the one in the settings file.
        let pinned = pin_url(&url, r#"{"api_key":"k","url":"https://other.example"}"#).unwrap();
        let blob: Value = serde_json::from_str(&pinned).unwrap();
        assert_eq!(blob["url"], "http://127.0.0.1:5000");
        assert_eq!(blob["api_key"], "k");
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn login_needs_a_server_that_may_get_the_key() {
        for (name, text) in [
            ("none", ""),
            ("http", "[brokers.openalgo]\nurl = \"http://example.com\"\n"),
        ] {
            let file = settings(name, text);
            let refused = announce_url(Some(&file), OutputFormat::Human);
            assert!(refused.is_err(), "{name}");
            std::fs::remove_file(file).unwrap();
        }
    }

    #[test]
    fn a_key_pasted_on_its_own_is_not_repeated() {
        let error = pin_url("https://mine.example", "\"s3cret\"").unwrap_err();
        assert!(!format!("{error:#}").contains("s3cret"), "{error:#}");
    }

    #[test]
    fn a_key_saved_for_one_server_is_not_sent_to_another() {
        let keyring = MemoryKeyring::new();
        keyring
            .set(
                &venue_account_key("openalgo"),
                r#"{"api_key":"k","url":"https://mine.example"}"#,
            )
            .unwrap();
        assert!(saved_login("https://mine.example", &keyring).is_ok());
        let error = saved_login("https://theirs.example", &keyring).unwrap_err();
        assert!(error.to_string().contains("was saved for"), "{error}");
    }

    #[test]
    fn a_refusal_is_still_rejected_after_the_status_line() {
        let refused = VenueError::Rejected {
            venue: "openalgo".into(),
            reason: "no".into(),
        };
        let error = report(Err(refused.into()), OutputFormat::Json).unwrap_err();
        let json = crate::cli::error::json_error(&error);
        assert!(json.contains(r#""code":"rejected""#), "{json}");
    }
}
