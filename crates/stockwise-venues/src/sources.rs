//! When another price source answers instead of the usual one, and what is said about it. Every place
//! that goes on to a second source uses the rule here.

use crate::VenueError;

/// Whether `error` says that the source failed, so that another one may answer. That a source has no
/// such symbol, or does not offer something, is an answer: another source could know another share under
/// the same name.
#[must_use]
pub fn failed(error: &VenueError) -> bool {
    !matches!(error, VenueError::NotFound(_) | VenueError::Unsupported(_))
}

/// Why `source`, a name for a reader, gave nothing, in a few words. The raw reply of a source says
/// nothing to the user.
#[must_use]
pub fn plain(source: &str, error: &VenueError) -> String {
    match error {
        VenueError::NotFound(_) => format!("{source} does not know this symbol"),
        VenueError::Http(raw) => match http_status(raw) {
            Some(status) => format!("{source} answered with an error (HTTP {status})"),
            None => format!("the request to {source} failed"),
        },
        VenueError::Parse(_) => format!("the answer of {source} could not be read"),
        VenueError::Timeout(_) => format!("{source} did not answer in time"),
        VenueError::Disconnected(_) => format!("{source} could not be reached"),
        VenueError::RateLimited { .. } => {
            format!("{source} got too many requests; try again later")
        }
        VenueError::Rejected { .. } => format!("{source} refused the request"),
        // Written by StockWise, such as for an unknown exchange prefix.
        other => other.to_string().replace("AUTO:", ""),
    }
}

/// The status in `yahoo: HTTP 502 <reply>`.
fn http_status(raw: &str) -> Option<u16> {
    let (_, rest) = raw.split_once(": HTTP ")?;
    rest.split_whitespace().next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_is_no_failure() {
        let text = || "x".to_string();
        for error in [
            VenueError::NotFound(text()),
            VenueError::Unsupported(text()),
        ] {
            assert!(!failed(&error), "{error}");
        }
        let refused = VenueError::Rejected {
            venue: text(),
            reason: text(),
        };
        let late = VenueError::RateLimited {
            venue: text(),
            retry_after_ms: None,
        };
        for error in [
            VenueError::Timeout(text()),
            VenueError::Disconnected(text()),
            VenueError::Http(text()),
            VenueError::Parse(text()),
            VenueError::AuthMissing(text()),
            refused,
            late,
        ] {
            assert!(failed(&error), "{error}");
        }
    }

    #[test]
    fn the_raw_reply_is_not_shown() {
        let raw = VenueError::Http("yahoo: HTTP 502 <html>".into());
        assert_eq!(
            plain("Yahoo", &raw),
            "Yahoo answered with an error (HTTP 502)"
        );
        let raw = VenueError::Parse("<html>".into());
        assert_eq!(
            plain("Yahoo", &raw),
            "the answer of Yahoo could not be read"
        );
    }
}
