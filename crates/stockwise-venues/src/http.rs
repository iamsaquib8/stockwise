//! Shared HTTP client construction, error mapping, and exact-`Decimal` JSON parsing helpers.

use crate::traits::VenueError;
use chrono::Utc;
use reqwest::{Client, Response, StatusCode};
use rust_decimal::Decimal;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::str::FromStr;
use std::time::Duration;
use stockwise_types::{Price, Qty};

/// Clean identifying user agent for outbound venue requests.
pub const USER_AGENT: &str = "stockwise/0.9";

/// Default per-request timeout in seconds.
pub const DEFAULT_TIMEOUT_SECS: u64 = 15;

/// Default TCP connect timeout in seconds (clamped to `timeout_secs`).
pub const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 5;

/// Build a hardened `reqwest::Client` with explicit connect and request timeouts,
/// redirects disabled (preventing custom broker credential headers from leaking
/// across origins), and the `stockwise/0.9` user agent.
pub fn build_http_client(timeout_secs: u64) -> Result<Client, VenueError> {
    finish(http_client_builder(timeout_secs))
}

/// [`build_http_client`] for requests that move an order: it ignores the proxy settings of the
/// environment, and opens a connection for each request, so that none is sent a second time because
/// an old connection had closed.
pub(crate) fn build_order_client(timeout_secs: u64) -> Result<Client, VenueError> {
    finish(
        http_client_builder(timeout_secs)
            .no_proxy()
            .pool_max_idle_per_host(0),
    )
}

fn finish(builder: reqwest::ClientBuilder) -> Result<Client, VenueError> {
    builder
        .build()
        .map_err(|e| VenueError::Http(format!("failed to build HTTP client: {e}")))
}

/// [`build_http_client`] for a program on this computer. A proxy of the user's settings has no part in
/// that, and would be sent what the program is told.
pub fn build_local_http_client(timeout_secs: u64) -> Result<Client, VenueError> {
    http_client_builder(timeout_secs)
        .no_proxy()
        .build()
        .map_err(|e| VenueError::Http(format!("failed to build HTTP client: {e}")))
}

pub(crate) fn http_client_builder(timeout_secs: u64) -> reqwest::ClientBuilder {
    let request_secs = timeout_secs.max(1);
    let connect_secs = DEFAULT_CONNECT_TIMEOUT_SECS.min(request_secs);
    Client::builder()
        .user_agent(USER_AGENT)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(connect_secs))
        .timeout(Duration::from_secs(request_secs))
}

/// Current UTC wall-clock timestamp in nanoseconds since the Unix epoch.
#[must_use]
pub fn now_ts_ns() -> i64 {
    Utc::now().timestamp_nanos_opt().unwrap_or(0)
}

/// Encode bytes as lowercase hexadecimal.
#[must_use]
pub fn bytes_to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Compute lowercase hexadecimal SHA-256 digest of `input`.
#[must_use]
pub fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    bytes_to_hex(&digest)
}

/// Map a transport-level `reqwest::Error` into [`VenueError`] without leaking URLs with secrets.
pub fn map_reqwest_error(venue: &str, err: reqwest::Error) -> VenueError {
    if err.is_timeout() {
        return VenueError::Timeout(format!("{venue}: request timed out"));
    }
    if err.is_connect() {
        return VenueError::Disconnected(format!("{venue}: connection failed"));
    }
    VenueError::Http(format!("{venue}: transport error: {}", err.without_url()))
}

/// Inspect HTTP status and read the body text, mapping 429/401/403/4xx/5xx cleanly.
pub async fn read_checked_body(venue: &str, resp: Response) -> Result<String, VenueError> {
    let status = resp.status();
    if status == StatusCode::TOO_MANY_REQUESTS {
        let retry_after_ms = resp
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|secs| secs.saturating_mul(1_000));
        return Err(VenueError::RateLimited {
            venue: venue.to_string(),
            retry_after_ms,
        });
    }
    let body = resp.text().await.map_err(|e| map_reqwest_error(venue, e))?;
    if status.is_success() {
        return Ok(body);
    }
    let snippet = truncate_snippet(&body, 200);
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return Err(VenueError::Rejected {
            venue: venue.to_string(),
            reason: format!("HTTP {} (auth rejected)", status.as_u16()),
        });
    }
    let detail = format!("{venue}: HTTP {} {snippet}", status.as_u16());
    Err(
        if status == StatusCode::NOT_FOUND && says_not_found(&body) {
            VenueError::NotFound(detail)
        } else {
            VenueError::Http(detail)
        },
    )
}

/// Whether a 404 is the venue's own answer that it has no such symbol, and not that of a proxy or
/// of a page that moved. Yahoo and Coinbase are the only keyless venues that answer so.
fn says_not_found(body: &str) -> bool {
    let Ok(body) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    let yahoo = |part: &str| body[part]["error"]["code"] == "Not Found";
    yahoo("chart") || yahoo("quoteSummary") || body["message"] == "NotFound"
}

pub(crate) fn truncate_snippet(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

/// Parse an exact `Decimal` from a JSON string or number (never converting through `f64`).
pub fn parse_decimal_value(value: &Value, field: &str) -> Result<Decimal, VenueError> {
    match value {
        Value::String(s) => parse_decimal_str(s, field),
        Value::Number(n) => parse_decimal_str(&n.to_string(), field),
        other => Err(VenueError::Parse(format!(
            "expected decimal string/number for '{field}', got {other}"
        ))),
    }
}

/// Parse an exact `Decimal` from a trimmed string.
pub fn parse_decimal_str(raw: &str, field: &str) -> Result<Decimal, VenueError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(VenueError::Parse(format!("empty decimal for '{field}'")));
    }
    Decimal::from_str(trimmed)
        .or_else(|_| Decimal::from_scientific(trimmed))
        .map_err(|e| VenueError::Parse(format!("invalid decimal for '{field}': {e}")))
}

/// Parse a strictly positive [`Price`] from a JSON string or number.
pub fn parse_price_value(value: &Value, field: &str) -> Result<Price, VenueError> {
    let d = parse_decimal_value(value, field)?;
    Price::try_new(d).map_err(|e| VenueError::Parse(format!("invalid price for '{field}': {e}")))
}

/// Parse a strictly positive [`Price`] from a string.
pub fn parse_price_str(raw: &str, field: &str) -> Result<Price, VenueError> {
    let d = parse_decimal_str(raw, field)?;
    Price::try_new(d).map_err(|e| VenueError::Parse(format!("invalid price for '{field}': {e}")))
}

/// Parse a [`Qty`] from a JSON string or number.
pub fn parse_qty_value(value: &Value, field: &str) -> Result<Qty, VenueError> {
    let d = parse_decimal_value(value, field)?;
    Ok(Qty::new(d))
}

/// Parse a [`Qty`] from a string.
pub fn parse_qty_str(raw: &str, field: &str) -> Result<Qty, VenueError> {
    let d = parse_decimal_str(raw, field)?;
    Ok(Qty::new(d))
}

/// Parse an optional positive [`Price`] from an optional JSON field (returns `Ok(None)` when absent or empty/zero).
pub fn parse_optional_price(
    value: Option<&Value>,
    field: &str,
) -> Result<Option<Price>, VenueError> {
    let Some(v) = value else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let d = parse_decimal_value(v, field)?;
    if d <= Decimal::ZERO {
        return Ok(None);
    }
    Price::try_new(d)
        .map(Some)
        .map_err(|e| VenueError::Parse(format!("invalid price for '{field}': {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_venues_own_words_mean_that_a_symbol_is_gone() {
        for body in [
            r#"{"chart":{"result":null,"error":{"code":"Not Found","description":"No data found, symbol may be delisted"}}}"#,
            r#"{"message":"NotFound"}"#,
        ] {
            assert!(says_not_found(body), "{body}");
        }
        for body in [
            "",
            "{}",
            "<html>404 Not Found</html>",
            r#"{"message":"Not Found"}"#,
            r#"{"chart":{"result":null,"error":{"code":"Unauthorized"}}}"#,
        ] {
            assert!(!says_not_found(body), "{body}");
        }
    }
}
