//! Secret wrapper and storage backends (OS keyring + in-memory test store).

use serde::Deserialize;
use std::collections::HashMap;
use std::fmt;
use std::sync::Mutex;
use thiserror::Error;

/// Keyring service name used for every StockWise venue entry.
pub const SERVICE: &str = "stockwise";

/// Prefix marking unconfigured template placeholder values.
pub const PLACEHOLDER_PREFIX: &str = "YOUR_";

/// Canonical keyring account key for a venue credential entry.
#[must_use]
pub fn venue_account_key(venue_id: &str) -> String {
    format!("venue:{venue_id}")
}

/// Typed error boundary for venue secret storage backends.
#[derive(Debug, Error)]
pub enum SecretError {
    /// No usable keyring backend is available in this environment.
    #[error("secret backend unavailable: {0}")]
    Unavailable(String),

    /// Underlying OS keyring operation failed.
    #[error("OS keyring error for account '{account}': {source}")]
    Keyring {
        /// Account key within [`SERVICE`].
        account: String,
        /// Underlying `keyring` crate error.
        #[source]
        source: keyring::Error,
    },

    /// In-memory secret store lock was poisoned.
    #[error("in-memory secret store lock poisoned")]
    LockPoisoned,

    /// Injected write failure (used by [`MemoryKeyring`] failure tests).
    #[error("secret write failed for account '{0}'")]
    WriteFailed(String),
}

/// A secret string whose `Debug` implementation never reveals its plaintext value.
#[derive(Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    /// Wrap a plaintext secret string.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Borrow the underlying plaintext value.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Returns `true` when the secret is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns `true` when non-blank and not a `YOUR_...` placeholder.
    #[must_use]
    pub fn is_real(&self) -> bool {
        is_real(&self.0)
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.0.is_empty() {
            "Secret(<empty>)"
        } else {
            "Secret(***)"
        })
    }
}

/// Returns `true` for a non-blank value that does not start with [`PLACEHOLDER_PREFIX`]
/// (ASCII case-insensitive).
#[must_use]
pub fn is_real(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return false;
    }
    let prefix = PLACEHOLDER_PREFIX.as_bytes();
    !trimmed
        .as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

/// Pluggable venue credential store (OS keyring in production, [`MemoryKeyring`] in tests).
pub trait SecretBackend: Send + Sync {
    /// Human-readable backend name (e.g. `"macOS Keychain"`).
    fn name(&self) -> &'static str;

    /// Returns `Ok(())` when secrets can be read/written via this backend.
    fn available(&self) -> Result<(), SecretError>;

    /// Retrieve the stored secret value for `account`, if present.
    fn get(&self, account: &str) -> Result<Option<String>, SecretError>;

    /// Persist `value` under `account`.
    fn set(&self, account: &str, value: &str) -> Result<(), SecretError>;

    /// Delete the entry for `account` (succeeds if already absent).
    fn delete(&self, account: &str) -> Result<(), SecretError>;
}

/// Platform OS keyring backend powered by the `keyring` crate.
#[derive(Debug, Clone, Copy, Default)]
pub struct OsKeyring;

impl OsKeyring {
    fn entry(account: &str) -> Result<keyring::Entry, SecretError> {
        keyring::Entry::new(SERVICE, account).map_err(|source| SecretError::Keyring {
            account: account.to_string(),
            source,
        })
    }
}

impl SecretBackend for OsKeyring {
    fn name(&self) -> &'static str {
        if cfg!(target_os = "macos") {
            "macOS Keychain"
        } else if cfg!(windows) {
            "Windows Credential Manager"
        } else {
            "Secret Service keyring"
        }
    }

    fn available(&self) -> Result<(), SecretError> {
        keyring::Entry::store_status()
            .as_ref()
            .map(|_| ())
            .map_err(|e| SecretError::Unavailable(e.to_string()))
    }

    fn get(&self, account: &str) -> Result<Option<String>, SecretError> {
        match Self::entry(account)?.get_password() {
            Ok(v) => Ok(Some(v)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(source) => Err(SecretError::Keyring {
                account: account.to_string(),
                source,
            }),
        }
    }

    fn set(&self, account: &str, value: &str) -> Result<(), SecretError> {
        Self::entry(account)?
            .set_password(value)
            .map_err(|source| SecretError::Keyring {
                account: account.to_string(),
                source,
            })
    }

    fn delete(&self, account: &str) -> Result<(), SecretError> {
        match Self::entry(account)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(source) => Err(SecretError::Keyring {
                account: account.to_string(),
                source,
            }),
        }
    }
}

/// Self-contained in-memory secret store for tests and ephemeral sessions.
#[derive(Default)]
pub struct MemoryKeyring {
    entries: Mutex<HashMap<String, String>>,
    fail_writes: bool,
}

impl fmt::Debug for MemoryKeyring {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.entries.lock().map(|m| m.len()).unwrap_or(0);
        f.debug_struct("MemoryKeyring")
            .field("entry_count", &count)
            .field("fail_writes", &self.fail_writes)
            .finish()
    }
}

impl MemoryKeyring {
    /// Create an empty in-memory keyring.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Create an in-memory keyring that fails every `set` call.
    #[must_use]
    pub fn failing_writes() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            fail_writes: true,
        }
    }
}

impl SecretBackend for MemoryKeyring {
    fn name(&self) -> &'static str {
        "in-memory keyring"
    }

    fn available(&self) -> Result<(), SecretError> {
        Ok(())
    }

    fn get(&self, account: &str) -> Result<Option<String>, SecretError> {
        let map = self.entries.lock().map_err(|_| SecretError::LockPoisoned)?;
        Ok(map.get(account).cloned())
    }

    fn set(&self, account: &str, value: &str) -> Result<(), SecretError> {
        if self.fail_writes {
            return Err(SecretError::WriteFailed(account.to_string()));
        }
        let mut map = self.entries.lock().map_err(|_| SecretError::LockPoisoned)?;
        map.insert(account.to_string(), value.to_string());
        Ok(())
    }

    fn delete(&self, account: &str) -> Result<(), SecretError> {
        let mut map = self.entries.lock().map_err(|_| SecretError::LockPoisoned)?;
        map.remove(account);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_debug_is_redacted() {
        let filled = Secret::new("super-secret-api-key-12345");
        let dbg = format!("{filled:?}");
        assert_eq!(dbg, "Secret(***)");
        assert!(!dbg.contains("super-secret"));
        assert_eq!(filled.expose(), "super-secret-api-key-12345");
        assert!(filled.is_real());

        let empty = Secret::default();
        assert_eq!(format!("{empty:?}"), "Secret(<empty>)");
        assert!(empty.is_empty());
        assert!(!empty.is_real());

        let placeholder = Secret::new("YOUR_API_KEY");
        assert!(!placeholder.is_real());
        assert_eq!(format!("{placeholder:?}"), "Secret(***)");
    }

    #[test]
    fn memory_keyring_roundtrip_and_delete_idempotency() {
        let kr = MemoryKeyring::new();
        assert!(kr.available().is_ok());
        assert_eq!(kr.get("binance-main").unwrap(), None);

        kr.set("binance-main", r#"{"key":"k1"}"#).unwrap();
        assert_eq!(
            kr.get("binance-main").unwrap().as_deref(),
            Some(r#"{"key":"k1"}"#)
        );

        kr.set("binance-main", r#"{"key":"k2"}"#).unwrap();
        assert_eq!(
            kr.get("binance-main").unwrap().as_deref(),
            Some(r#"{"key":"k2"}"#)
        );

        kr.delete("binance-main").unwrap();
        assert_eq!(kr.get("binance-main").unwrap(), None);
        // Deleting a missing entry succeeds cleanly.
        kr.delete("binance-main").unwrap();
    }

    #[test]
    fn memory_keyring_failing_writes_returns_typed_error() {
        let kr = MemoryKeyring::failing_writes();
        let err = kr.set("acct", "val").unwrap_err();
        assert!(matches!(err, SecretError::WriteFailed(ref a) if a == "acct"));
        assert_eq!(kr.get("acct").unwrap(), None);
    }

    #[test]
    fn memory_keyring_debug_is_redacted() {
        let kr = MemoryKeyring::new();
        kr.set("binance-main", "top-secret-token-xyz").unwrap();
        let dbg = format!("{kr:?}");
        assert!(!dbg.contains("top-secret-token-xyz"));
        assert!(dbg.contains("entry_count: 1"));
    }

    #[test]
    fn is_real_trims_before_placeholder_check() {
        assert!(!is_real(" YOUR_KEY"));
        assert!(!is_real("your_api_key"));
        assert!(!is_real("  "));
        assert!(is_real("  live_tok "));
        assert!(!is_real("YOUR_TOKEN"));
        assert!(!is_real(""));
    }
}
