//! Whether a stored broker login still looks valid, judged offline.
//!
//! This is a hint for the user, never an authorization check: a token's signature is not
//! verified and the broker may end a session earlier than its token says.

use crate::feeds::yahoo_stream::base64;
use crate::http::sha256_hex;
use crate::secrets::{Secret, SecretBackend, SecretError, venue_account_key};
use chrono::{DateTime, Duration, FixedOffset, NaiveTime, Utc};
use serde::Serialize;
use serde_json::Value;
use std::fmt;

/// A login with less time left than this is reported as expiring soon.
const SOON: Duration = Duration::hours(1);

/// India Standard Time, UTC+05:30.
pub(crate) const IST: FixedOffset = FixedOffset::east_opt(19_800).expect("valid offset");

/// How a stored login looks at a given time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginState {
    /// More than an hour is left.
    Active,
    /// An hour or less is left.
    ExpiringSoon,
    /// The expiry time has passed.
    Expired,
    /// Nothing stored says when the login expires.
    Unknown,
}

/// The state of a stored login, with its expiry time when that is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Login {
    /// State at the time asked about.
    pub state: LoginState,
    /// When the login expires.
    pub expires_at: Option<DateTime<Utc>>,
}

impl fmt::Display for Login {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(at) = self.expires_at else {
            return f.write_str("unknown, no expiry time stored");
        };
        let at = at.with_timezone(&IST).format("%d %b %Y %H:%M IST");
        match self.state {
            LoginState::Active => write!(f, "active until {at}"),
            LoginState::ExpiringSoon => write!(f, "expires soon, at {at}"),
            LoginState::Expired => write!(f, "expired at {at}, log in again"),
            LoginState::Unknown => f.write_str("unknown"),
        }
    }
}

/// Field of the credential JSON that holds the token which expires, for brokers that use one.
fn token_field(venue_id: &str) -> Option<&'static str> {
    match venue_id {
        "angel" => Some("jwt_token"),
        "zerodha" | "upstox" | "dhan" | "fyers" => Some("access_token"),
        _ => None,
    }
}

fn token(venue_id: &str, credentials: &str) -> Option<Secret> {
    let blob: Value = serde_json::from_str(credentials).ok()?;
    let secret = Secret::new(blob.get(token_field(venue_id)?)?.as_str()?);
    secret.is_real().then_some(secret)
}

/// The `exp` time inside a JWT, or `None` for any other token.
fn jwt_expiry(token: &str) -> Option<DateTime<Utc>> {
    let mut parts = token.trim().split('.');
    let (_, payload, _) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    // JWTs use the URL-safe base64 alphabet.
    let bytes = base64(&payload.replace('-', "+").replace('_', "/"))?;
    let claims: Value = serde_json::from_slice(&bytes).ok()?;
    let exp = claims.get("exp")?;
    let secs = exp.as_i64().or_else(|| exp.as_f64().map(|s| s as i64))?;
    DateTime::from_timestamp(secs, 0).filter(|_| secs > 0)
}

/// Kite Connect morning token flush window note (IST).
pub const ZERODHA_FLUSH_WINDOW: &str = "Kite tokens may flush between 06:00 and 08:30 IST";

/// Optional broker-specific note about daily session flush behaviour.
#[must_use]
pub fn flush_note(venue_id: &str) -> Option<&'static str> {
    (venue_id == "zerodha").then_some(ZERODHA_FLUSH_WINDOW)
}

/// Kite access tokens end at 06:00 IST. The first one after the token was saved is the latest
/// it can last. (Zerodha may flush tokens during the 06:00–08:30 IST morning window.)
fn next_six_am_ist(saved: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let six = NaiveTime::from_hms_opt(6, 0, 0)?;
    let local = saved.with_timezone(&IST).naive_local();
    let day = if local.time() < six {
        local.date()
    } else {
        local.date().succ_opt()?
    };
    let at = day.and_time(six).and_local_timezone(IST).single()?;
    Some(at.with_timezone(&Utc))
}

/// Keyring account holding when a login was saved and the hash of its token, kept apart from
/// what the user typed. Two logins at once, or an older program, can leave another token's time.
fn saved_at_key(venue_id: &str) -> String {
    format!("{}:saved_at", venue_account_key(venue_id))
}

/// State at `now` of the login in `credentials` (the stored JSON), or `None` for a venue whose
/// credentials do not expire daily.
#[must_use]
pub fn login(
    venue_id: &str,
    credentials: &str,
    backend: &dyn SecretBackend,
    now: DateTime<Utc>,
) -> Option<Login> {
    token_field(venue_id)?;
    let expires_at = token(venue_id, credentials).and_then(|token| {
        if venue_id != "zerodha" {
            return jwt_expiry(token.expose());
        }
        let saved = backend.get(&saved_at_key(venue_id)).ok()??;
        let (saved, hash) = saved.split_once(' ')?;
        if hash != sha256_hex(token.expose()) {
            return None;
        }
        let saved = DateTime::parse_from_rfc3339(saved).ok()?.to_utc();
        (saved <= now).then(|| next_six_am_ist(saved))?
    });
    let state = match expires_at {
        None => LoginState::Unknown,
        Some(at) if at <= now => LoginState::Expired,
        Some(at) if at - now <= SOON => LoginState::ExpiringSoon,
        Some(_) => LoginState::Active,
    };
    Some(Login { state, expires_at })
}

/// Store `credentials` exactly as given. For Zerodha, whose token does not say when it expires,
/// the time is recorded in an entry of its own.
pub fn store_credentials(
    venue_id: &str,
    credentials: &str,
    backend: &dyn SecretBackend,
    now: DateTime<Utc>,
) -> Result<(), SecretError> {
    let key = venue_account_key(venue_id);
    if venue_id != "zerodha" {
        return backend.set(&key, credentials);
    }
    let new = token(venue_id, credentials);
    // Saving the same token again does not make it last longer.
    let old = backend.get(&key)?.and_then(|old| token(venue_id, &old));
    backend.set(&key, credentials)?;
    if let Some(new) = new.filter(|new| old.as_ref() != Some(new)) {
        let saved = format!("{} {}", now.to_rfc3339(), sha256_hex(new.expose()));
        // The login itself is stored; without this the state is only "unknown".
        let _ = backend.set(&saved_at_key(venue_id), &saved);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::MemoryKeyring;

    // {"exp":1798000000} = 23 Dec 2026 09:56:40 IST, unpadded and URL-safe.
    const JWT: &str = "eyJhbGciOiJIUzI1NiJ9.eyJleHAiOjE3OTgwMDAwMDB9.c2ln";
    const EXP: i64 = 1_798_000_000;

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(secs, 0).unwrap()
    }

    fn utc(raw: &str) -> DateTime<Utc> {
        raw.parse().unwrap()
    }

    fn state(venue: &str, blob: &str, now: DateTime<Utc>) -> LoginState {
        login(venue, blob, &MemoryKeyring::new(), now)
            .unwrap()
            .state
    }

    #[test]
    fn a_jwt_says_when_it_expires() {
        for (venue, field) in [
            ("angel", "jwt_token"),
            ("dhan", "access_token"),
            ("upstox", "access_token"),
            ("fyers", "access_token"),
        ] {
            let blob = format!(r#"{{"{field}":"{JWT}"}}"#);
            for (now, want) in [
                (EXP - 3601, LoginState::Active),
                (EXP - 3600, LoginState::ExpiringSoon),
                (EXP - 1, LoginState::ExpiringSoon),
                (EXP, LoginState::Expired),
            ] {
                assert_eq!(state(venue, &blob, at(now)), want, "{venue} at {now}");
            }
        }
    }

    #[test]
    fn a_token_without_a_readable_expiry_is_unknown_and_never_shown() {
        for token in [
            "opaque-token",
            "a.b",
            "a.%%%.c",
            "a.e30.c",
            "a.b.c.d",
            // {"exp":"soon"}, {"exp":-5} and {"exp":1e300}
            "a.eyJleHAiOiJzb29uIn0.c",
            "a.eyJleHAiOi01fQ.c",
            "a.eyJleHAiOjFlMzAwfQ.c",
            "YOUR_TOKEN",
            "",
        ] {
            let blob = format!(r#"{{"access_token":"{token}"}}"#);
            let got = login("dhan", &blob, &MemoryKeyring::new(), at(EXP)).unwrap();
            assert_eq!((got.state, got.expires_at), (LoginState::Unknown, None));
            assert_eq!(got.to_string(), "unknown, no expiry time stored");
        }
        for blob in ["not json", "[]", r#"{"access_token":7}"#, "{}"] {
            assert_eq!(state("dhan", blob, at(EXP)), LoginState::Unknown);
        }
        assert!(login("alpaca", "{}", &MemoryKeyring::new(), at(EXP)).is_none());
    }

    #[test]
    fn zerodha_ends_at_the_next_six_am_in_india() {
        let blob = r#"{"access_token":"opaque"}"#;
        // Saved 09:00 IST, and 05:00 IST before the cut-off of the same day.
        for (saved, expiry) in [
            ("2026-12-22T03:30:00Z", "2026-12-23T00:30:00Z"),
            ("2026-12-21T23:30:00Z", "2026-12-22T00:30:00Z"),
            ("2026-12-22T00:30:00Z", "2026-12-23T00:30:00Z"),
        ] {
            let kr = MemoryKeyring::new();
            store_credentials("zerodha", blob, &kr, utc(saved)).unwrap();
            assert_eq!(kr.get("venue:zerodha").unwrap().unwrap(), blob);
            let got = login("zerodha", blob, &kr, utc(saved)).unwrap();
            assert_eq!(got.expires_at, Some(utc(expiry)), "{saved}");
            let later = login("zerodha", blob, &kr, utc(expiry)).unwrap();
            assert_eq!(later.state, LoginState::Expired);
        }
        let shown = Login {
            state: LoginState::Active,
            expires_at: Some(utc("2026-12-23T00:30:00Z")),
        };
        assert_eq!(shown.to_string(), "active until 23 Dec 2026 06:00 IST");
    }

    #[test]
    fn zerodha_without_a_usable_save_time_is_unknown() {
        let (old, new) = (r#"{"access_token":"a"}"#, r#"{"access_token":"b"}"#);
        let (day1, day2) = (utc("2026-12-22T04:00:00Z"), utc("2026-12-23T04:00:00Z"));
        let kr = MemoryKeyring::new();
        kr.set("venue:zerodha", old).unwrap();
        let state = |blob, now| login("zerodha", blob, &kr, now).unwrap().state;
        assert_eq!(state(old, day1), LoginState::Unknown);
        // An entry from before save times stays unknown when the same token is pasted again.
        store_credentials("zerodha", old, &kr, day1).unwrap();
        assert_eq!(state(old, day1), LoginState::Unknown);

        store_credentials("zerodha", new, &kr, day1).unwrap();
        assert_eq!(state(new, day1), LoginState::Active);
        assert_eq!(state(new, day1 - Duration::hours(1)), LoginState::Unknown);
        // A time that belongs to another token says nothing about this one.
        assert_eq!(state(old, day1), LoginState::Unknown);
        assert!(
            !kr.get("venue:zerodha:saved_at")
                .unwrap()
                .unwrap()
                .contains("\"b\"")
        );
        // Pasting yesterday's token again does not renew it.
        store_credentials("zerodha", new, &kr, day2).unwrap();
        assert_eq!(state(new, day2), LoginState::Expired);
    }
}
