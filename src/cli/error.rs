//! Structured `{"error": {"code", "message"}}` output for `--json` failures.

use clap::error::ErrorKind;
use serde_json::json;
use stockwise_mcp::io_code;
use stockwise_types::InstrumentId;

use super::config::ConfigError;

/// Failures raised by the CLI itself, typed so `--json` can report a stable code.
#[derive(Debug, thiserror::Error)]
pub enum CliError {
    /// An order or live run was refused by a safety check.
    #[error("{0}")]
    Rejected(String),
    /// An argument has a value the command cannot use.
    #[error("{0}")]
    InvalidInput(String),
    /// The official files of an exchange do not have this share.
    #[error("{message}")]
    NotInFiles {
        /// The share as it was understood.
        id: InstrumentId,
        /// What symbols of that exchange end in.
        suffix: &'static str,
        /// What to tell the user.
        message: String,
    },
    /// `run --once` ended without a price that it needs, so it did not decide on every share.
    #[error("{message}")]
    PricesMissing {
        /// What to tell the user.
        message: String,
        /// The shares without a price.
        missing: Vec<String>,
        /// The shares that were not decided on, also for want of the price of another one.
        not_decided: Vec<String>,
        /// The shares whose day is done.
        decided: Vec<String>,
        /// Whether this is to have the exit code [`PARTLY`].
        partly: bool,
    },
}

/// Exit code of a `run --once --wait` that decided on some shares and had no price for others.
const PARTLY: u8 = 3;

/// The exit code of a failed command.
pub fn exit_code(err: &anyhow::Error) -> u8 {
    match err.chain().find_map(|e| e.downcast_ref()) {
        Some(CliError::PricesMissing { partly: true, .. }) => PARTLY,
        _ => 1,
    }
}

/// `bail!` with [`CliError::Rejected`].
macro_rules! bail_rejected {
    ($($t:tt)*) => {
        return Err($crate::cli::error::CliError::Rejected(format!($($t)*)).into())
    };
}

/// `bail!` with [`CliError::InvalidInput`].
macro_rules! bail_invalid {
    ($($t:tt)*) => {
        return Err($crate::cli::error::CliError::InvalidInput(format!($($t)*)).into())
    };
}

pub(crate) use {bail_invalid, bail_rejected};

/// Stable code from the first typed error in the chain; untyped failures are `"error"`.
pub(super) fn error_code(err: &anyhow::Error) -> &'static str {
    err.chain()
        .find_map(|e| {
            if let Some(e) = e.downcast_ref::<CliError>() {
                Some(match e {
                    CliError::Rejected(_) => "rejected",
                    CliError::InvalidInput(_) | CliError::NotInFiles { .. } => "invalid_input",
                    CliError::PricesMissing { .. } => "prices_missing",
                })
            } else if let Some(e) = e.downcast_ref::<ConfigError>() {
                Some(match e {
                    ConfigError::Io(e) => io_code(e),
                    _ => "invalid_input",
                })
            } else if e.is::<chrono::ParseError>() {
                Some("invalid_input")
            } else {
                stockwise_mcp::error_code(e)
            }
        })
        .unwrap_or("error")
}

fn render(code: &str, message: &str) -> String {
    json!({"error": {"code": code, "message": message}}).to_string()
}

/// One-line JSON for a failed command, with the whole cause chain in `message`.
#[must_use]
pub fn json_error(err: &anyhow::Error) -> String {
    let (code, message) = (error_code(err), format!("{err:#}"));
    if let Some(CliError::PricesMissing {
        missing,
        not_decided,
        decided,
        ..
    }) = err.chain().find_map(|e| e.downcast_ref())
    {
        let error = json!({
            "code": code,
            "message": message,
            "missing": missing,
            "not_decided": not_decided,
            "decided": decided,
        });
        return json!({ "error": error }).to_string();
    }
    render(code, &message)
}

/// The same failure as an answer of the AI server.
pub(super) fn for_ai(err: &anyhow::Error) -> stockwise_mcp::ToolError {
    stockwise_mcp::ToolError::new(error_code(err), format!("{err:#}"))
}

/// One-line JSON for arguments clap refused, without its usage and help hints.
#[must_use]
pub fn json_usage_error(err: &clap::Error) -> String {
    if err.kind() == ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand {
        return render("usage", "missing subcommand; run the command with --help");
    }
    let text = err.to_string();
    let message = text.split("\n\n").next().unwrap_or_default();
    render(
        "usage",
        message.strip_prefix("error: ").unwrap_or(message).trim(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;
    use clap::Parser;
    use stockwise_engine::EngineError;
    use stockwise_venues::VenueError;

    fn parse(line: &str) -> (String, String) {
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        let field = |k: &str| v["error"][k].as_str().unwrap().to_string();
        (field("code"), field("message"))
    }

    #[test]
    fn code_comes_from_the_typed_cause_under_any_context() {
        let cases: [(anyhow::Error, &str); 6] = [
            (VenueError::Timeout("yahoo".into()).into(), "network"),
            (VenueError::AuthMissing("alpaca".into()).into(), "auth"),
            (EngineError::OrderNotFound("x".into()).into(), "not_found"),
            (EngineError::LiveNotConfirmed.into(), "rejected"),
            (
                "A:B:C"
                    .parse::<stockwise_types::InstrumentId>()
                    .unwrap_err()
                    .into(),
                "invalid_input",
            ),
            (anyhow::anyhow!("network timeout"), "error"),
        ];
        for (err, want) in cases {
            let wrapped = Err::<(), _>(err).context("outer").unwrap_err();
            let (code, message) = parse(&json_error(&wrapped));
            assert_eq!(code, want, "{message}");
            assert!(message.starts_with("outer: "));
        }
    }

    #[test]
    fn a_start_without_all_prices_names_the_shares_and_has_its_own_exit_code() {
        for (partly, want) in [(true, 3), (false, 1)] {
            let err = CliError::PricesMissing {
                message: "no price".into(),
                missing: vec!["AUTO:MSFT".into()],
                not_decided: vec!["AUTO:MSFT".into(), "AUTO:NVDA".into()],
                decided: vec!["AUTO:AAPL".into()],
                partly,
            };
            // As with `--file`, which adds the line of the share.
            let err = anyhow::Error::from(err).context("line 3 of `list.txt`");
            assert_eq!(exit_code(&err), want);
            let v: serde_json::Value = serde_json::from_str(&json_error(&err)).unwrap();
            let want = json!({
                "code": "prices_missing",
                "message": "line 3 of `list.txt`: no price",
                "missing": ["AUTO:MSFT"],
                "not_decided": ["AUTO:MSFT", "AUTO:NVDA"],
                "decided": ["AUTO:AAPL"],
            });
            assert_eq!(v["error"], want);
        }
        assert_eq!(exit_code(&anyhow::anyhow!("other")), 1);
    }

    #[tokio::test]
    async fn bad_quantities_are_invalid_input() {
        let cfg = crate::cli::config::WorkspaceConfig::default();
        for qty in ["-5", "0", "abc"] {
            let (side, format) = (stockwise_types::Side::Buy, crate::cli::OutputFormat::Json);
            let prices = crate::cli::paper::Terms {
                limit: Some("150"),
                ..Default::default()
            };
            let order =
                crate::cli::paper::order(&cfg, side, "AAPL", qty, prices, true, false, format);
            let err = order.await.unwrap_err();
            assert_eq!(parse(&json_error(&err)).0, "invalid_input", "{err:#}");
        }
    }

    #[test]
    fn usage_error_keeps_the_reason_and_drops_the_help_text() {
        let err = crate::cli::Cli::try_parse_from(["stockwise", "--json", "nope"]).unwrap_err();
        let (code, message) = parse(&json_usage_error(&err));
        assert_eq!(code, "usage");
        assert!(message.contains("nope"), "{message}");
        assert!(!message.contains("Usage:") && !message.starts_with("error:"));

        let bare = crate::cli::Cli::try_parse_from(["stockwise", "--json", "vault"]).unwrap_err();
        assert!(
            parse(&json_usage_error(&bare))
                .1
                .contains("missing subcommand")
        );
    }
}
