//! Structured `{"error": {"code", "message"}}` output for `--json` failures.

use clap::error::ErrorKind;
use serde_json::json;
use stockwise_engine::EngineError;
use stockwise_types::TypesError;
use stockwise_venues::VenueError;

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

fn engine_code(err: &EngineError) -> &'static str {
    match err {
        EngineError::RiskRejected { .. }
        | EngineError::InsufficientCash { .. }
        | EngineError::ShortNotAllowed(_)
        | EngineError::LiveNotConfirmed => "rejected",
        EngineError::Types(_)
        | EngineError::InvalidParameter { .. }
        | EngineError::InvalidStrategySpec(_)
        | EngineError::TomlInlineParse(_)
        | EngineError::TomlParse { .. } => "invalid_input",
        EngineError::OrderNotFound(_) => "not_found",
        EngineError::Io { source, .. } => io_code(source),
        EngineError::VenueError(_) => "venue",
        _ => "error",
    }
}

fn venue_code(err: &VenueError) -> &'static str {
    match err {
        VenueError::AuthMissing(_) | VenueError::Secret(_) => "auth",
        VenueError::Disconnected(_) | VenueError::Timeout(_) => "network",
        VenueError::RateLimited { .. } => "rate_limited",
        VenueError::Rejected { .. } => "rejected",
        VenueError::Unsupported(_) => "invalid_input",
        VenueError::NotFound(_) => "not_found",
        _ => "venue",
    }
}

fn io_code(err: &std::io::Error) -> &'static str {
    if err.kind() == std::io::ErrorKind::NotFound {
        "not_found"
    } else {
        "io"
    }
}

/// Stable code from the first typed error in the chain; untyped failures are `"error"`.
fn error_code(err: &anyhow::Error) -> &'static str {
    err.chain()
        .find_map(|e| {
            if let Some(e) = e.downcast_ref::<CliError>() {
                Some(match e {
                    CliError::Rejected(_) => "rejected",
                    CliError::InvalidInput(_) => "invalid_input",
                })
            } else if let Some(e) = e.downcast_ref::<VenueError>() {
                Some(venue_code(e))
            } else if let Some(e) = e.downcast_ref::<EngineError>() {
                Some(engine_code(e))
            } else if let Some(e) = e.downcast_ref::<std::io::Error>() {
                Some(io_code(e))
            } else if let Some(ConfigError::Io(e)) = e.downcast_ref::<ConfigError>() {
                Some(io_code(e))
            } else {
                (e.is::<ConfigError>()
                    || e.is::<TypesError>()
                    || e.is::<rust_decimal::Error>()
                    || e.is::<chrono::ParseError>())
                .then_some("invalid_input")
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
    render(error_code(err), &format!("{err:#}"))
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
    fn refused_orders_and_bad_values_get_their_own_codes() {
        let mut cfg = crate::cli::config::WorkspaceConfig::default();
        let mut code = |qty: &str, armed: bool| {
            cfg.risk.kill_switch_armed = armed;
            let err =
                crate::cli::validate_order_preview(&cfg, "buy", "AAPL", qty, Some("150"), false)
                    .unwrap_err();
            parse(&json_error(&err)).0
        };
        assert_eq!(code("1000000", false), "rejected");
        assert_eq!(code("1", true), "rejected");
        assert_eq!(code("-5", false), "invalid_input");
        assert_eq!(code("abc", false), "invalid_input");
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
