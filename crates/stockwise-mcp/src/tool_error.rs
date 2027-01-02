//! Errors with a `code`, the same ones in the answers of the AI server and in `--json` output.

use crate::DISCLAIMER;
use serde_json::{Value, json};
use std::error::Error;
use stockwise_engine::EngineError;
use stockwise_types::{TypesError, folders::FolderError};
use stockwise_vault::VaultError;
use stockwise_venues::VenueError;
use stockwise_venues::references::TooFewBars;

/// Why a tool gave no result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolError {
    /// What kind of failure it is, one of the codes of `--json` errors.
    pub code: &'static str,
    /// What went wrong, for a person or an AI app to read.
    pub message: String,
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for ToolError {}

impl ToolError {
    /// A failure of another kind than the ones below.
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// An argument, or a file it names, cannot be used.
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new("invalid_input", message)
    }

    /// A safety check refused it.
    pub fn rejected(message: impl Into<String>) -> Self {
        Self::new("rejected", message)
    }

    /// There is no connection to the venues.
    pub(crate) fn offline(message: impl Into<String>) -> Self {
        Self::new("network", message)
    }

    /// `message`, with the code of what caused it.
    pub fn caused_by(cause: &(dyn Error + 'static), message: impl Into<String>) -> Self {
        let mut next = Some(cause);
        while let Some(cause) = next {
            if let Some(code) = error_code(cause) {
                return Self::new(code, message);
            }
            next = cause.source();
        }
        Self::new("error", message)
    }

    /// The same failure in other words.
    #[must_use]
    pub(crate) fn reworded(self, words: impl FnOnce(&str) -> String) -> Self {
        Self {
            message: words(&self.message),
            ..self
        }
    }
}

/// What an AI app gets. `error` is what apps read before there was a `code`.
pub(crate) fn error_answer(code: &str, message: &str) -> Value {
    json!({
        "error": message,
        "code": code,
        "message": message,
        "disclaimer": DISCLAIMER,
    })
}

/// The error alone, with the code of its cause.
pub(crate) fn plain<E: Error + 'static>(cause: E) -> ToolError {
    let message = cause.to_string();
    ToolError::caused_by(&cause, message)
}

/// The error after `what` was tried, as in "failed to open vault: ...".
pub(crate) fn saying<E: Error + 'static>(
    what: impl std::fmt::Display,
) -> impl FnOnce(E) -> ToolError {
    move |cause| {
        let message = format!("{what}: {cause}");
        ToolError::caused_by(&cause, message)
    }
}

/// An `anyhow` error with all its causes in the message.
pub(crate) fn whole(error: anyhow::Error) -> ToolError {
    ToolError::caused_by(error.as_ref(), format!("{error:#}"))
}

/// The code of `err` itself, without looking at its causes. `None` if it is of no known type.
#[must_use]
pub fn error_code(err: &(dyn Error + 'static)) -> Option<&'static str> {
    if let Some(e) = err.downcast_ref::<ToolError>() {
        Some(e.code)
    } else if let Some(e) = err.downcast_ref::<VenueError>() {
        Some(venue_code(e))
    } else if let Some(e) = err.downcast_ref::<EngineError>() {
        Some(engine_code(e))
    } else if let Some(e) = err.downcast_ref::<VaultError>() {
        // Like any other file of a newer version.
        e.is_newer().then_some("invalid_input")
    } else if err.is::<TooFewBars>() {
        Some("invalid_input")
    } else if let Some(e) = err.downcast_ref::<std::io::Error>() {
        Some(io_code(e))
    } else if let Some(e) = err.downcast_ref::<FolderError>() {
        Some(match e {
            FolderError::NotAFullPath { .. } => "invalid_input",
            FolderError::NotWritable { .. } => "io",
        })
    } else {
        (err.is::<TypesError>() || err.is::<rust_decimal::Error>()).then_some("invalid_input")
    }
}

fn engine_code(err: &EngineError) -> &'static str {
    match err {
        EngineError::RiskRejected { .. }
        | EngineError::InsufficientCash { .. }
        | EngineError::ShortNotAllowed(_)
        | EngineError::CurrencyChanged(_)
        | EngineError::SplitUnknown
        | EngineError::LiveNotConfirmed => "rejected",
        EngineError::Types(_)
        | EngineError::InvalidParameter { .. }
        | EngineError::InvalidStrategySpec(_)
        | EngineError::InvalidCorporateEvents(_)
        | EngineError::TomlInlineParse(_)
        | EngineError::TomlParse { .. }
        | EngineError::NewerStrategyFile { .. }
        | EngineError::NewerPaperLedger { .. }
        | EngineError::NewerSignalLog { .. }
        | EngineError::NewerScreens { .. }
        | EngineError::NewerAlertNotes { .. } => "invalid_input",
        EngineError::OrderNotFound(_) => "not_found",
        EngineError::Io { source, .. } | EngineError::PaperFolder { source, .. } => io_code(source),
        EngineError::PaperCopy { .. } => "io",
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

/// The code of a failure to read or write a file.
#[must_use]
pub fn io_code(err: &std::io::Error) -> &'static str {
    if err.kind() == std::io::ErrorKind::NotFound {
        "not_found"
    } else {
        "io"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_code_is_that_of_the_first_known_cause() {
        let late = || VenueError::Timeout("yahoo".into());
        assert_eq!(plain(late()), ToolError::new("network", late().to_string()));
        let wrapped = whole(anyhow::Error::from(late()).context("no bars"));
        assert_eq!(wrapped.code, "network");
        assert_eq!(wrapped.message, format!("no bars: {}", late()));
        assert_eq!(whole(anyhow::anyhow!("something else")).code, "error");
        let other = wrapped.reworded(|why| format!("INFY.NS: {why}"));
        assert_eq!(other.code, "network");
        assert!(other.message.starts_with("INFY.NS: no bars: "));
    }
}
