//! Scoped API keys stored in the OS keyring (`SecretBackend`), constant-time hash verification,
//! per-key token-bucket rate limiting, and explicit `--trust-proxy` CIDR IP resolution.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use stockwise_venues::{SecretBackend, SecretError};
use thiserror::Error;

/// Keyring account storing the JSON index of gateway API key metadata (hashes only, never raw keys).
pub const GATEWAY_KEYS_ACCOUNT: &str = "gateway:keys";

/// Prefix for generated StockWise gateway API keys.
pub const KEY_PREFIX: &str = "swk_";

/// Permission scope granted to a gateway API key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApiKeyScope {
    /// Read-only quotes, history, books, health, and backtest log.
    Read,
    /// Read + Analyzer/Paper order placement, cancellation, and smart orders.
    Paper,
    /// Inbound webhook submission (also implies `Read` for symbol/quote resolution).
    Webhook,
}

impl ApiKeyScope {
    /// Whether this scope permits read-only endpoints.
    #[must_use]
    pub const fn allows_read(self) -> bool {
        true
    }

    /// Whether this scope permits paper/analyzer order mutations.
    #[must_use]
    pub const fn allows_paper_order(self) -> bool {
        matches!(self, Self::Paper)
    }

    /// Whether this scope permits inbound webhook submission.
    #[must_use]
    pub const fn allows_webhook(self) -> bool {
        matches!(self, Self::Webhook | Self::Paper)
    }
}

impl FromStr for ApiKeyScope {
    type Err = AuthError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "read" => Ok(Self::Read),
            "paper" => Ok(Self::Paper),
            "webhook" => Ok(Self::Webhook),
            other => Err(AuthError::InvalidScope(other.to_string())),
        }
    }
}

/// Persisted metadata for a single gateway API key (stores only the SHA-256 hex digest).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiKeyRecord {
    /// Unique human-readable key name (e.g. `"tv-bot"`).
    pub name: String,
    /// Hex-encoded SHA-256 digest of the plaintext API key.
    pub sha256_hex: String,
    /// Granted permission scope.
    pub scope: ApiKeyScope,
    /// Optional default broker profile bound to this key for unmodified `/api/v1` clients.
    pub broker_profile: Option<String>,
    /// Maximum requests per second allowed for this key (`0` = default 20 rps).
    pub rate_limit_rps: u32,
    /// UTC creation timestamp.
    pub created_at: DateTime<Utc>,
}

/// Non-secret metadata returned when listing keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ApiKeySummary {
    /// Unique key name.
    pub name: String,
    /// Granted scope.
    pub scope: ApiKeyScope,
    /// Optional bound broker profile.
    pub broker_profile: Option<String>,
    /// Per-second rate limit.
    pub rate_limit_rps: u32,
    /// UTC creation timestamp.
    pub created_at: DateTime<Utc>,
}

impl From<&ApiKeyRecord> for ApiKeySummary {
    fn from(rec: &ApiKeyRecord) -> Self {
        Self {
            name: rec.name.clone(),
            scope: rec.scope,
            broker_profile: rec.broker_profile.clone(),
            rate_limit_rps: rec.rate_limit_rps,
            created_at: rec.created_at,
        }
    }
}

/// Returned exactly once when a new key is created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedKey {
    /// Non-secret metadata.
    pub summary: ApiKeySummary,
    /// Plaintext API key (never stored or returned again).
    pub plaintext: String,
}

/// Authenticated caller context extracted from a verified API key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthIdentity {
    /// Human-readable key name.
    pub key_name: String,
    /// Granted scope.
    pub scope: ApiKeyScope,
    /// Bound broker profile, if any.
    pub broker_profile: Option<String>,
}

/// Typed errors for key management and request authentication.
#[derive(Debug, Error)]
pub enum AuthError {
    /// Key name is empty or contains invalid characters.
    #[error("invalid key name `{0}`: use 1-48 ASCII letters, digits, `-` or `_`")]
    InvalidName(String),
    /// Unknown scope string.
    #[error("invalid scope `{0}`: expected `read`, `paper`, or `webhook`")]
    InvalidScope(String),
    /// Key with the same name already exists.
    #[error("API key `{0}` already exists; revoke it first or choose another name")]
    DuplicateName(String),
    /// Key name was not found.
    #[error("API key `{0}` not found")]
    NotFound(String),
    /// Underlying OS keyring / secret backend error.
    #[error("secret backend error: {0}")]
    Secret(#[from] SecretError),
    /// Corrupt key registry JSON in secret backend.
    #[error("corrupt gateway key registry in secret backend")]
    CorruptRegistry,
    /// OS entropy source failed.
    #[error("random generator error: {0}")]
    Entropy(String),
    /// Invalid CIDR expression for `--trust-proxy`.
    #[error("invalid CIDR `{0}`: expected e.g. `127.0.0.1/32` or `10.0.0.0/8`")]
    InvalidCidr(String),
}

/// Parsed IPv4 or IPv6 CIDR network used for `--trust-proxy` allowlisting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpCidr {
    V4 { network: u32, prefix: u8 },
    V6 { network: u128, prefix: u8 },
}

impl IpCidr {
    /// Whether `ip` falls within this CIDR block.
    #[must_use]
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (*self, ip) {
            (Self::V4 { network, prefix }, IpAddr::V4(v4)) => {
                let mask = if prefix == 0 {
                    0
                } else {
                    !0_u32 << (32 - prefix)
                };
                (u32::from(v4) & mask) == network
            }
            (Self::V6 { network, prefix }, IpAddr::V6(v6)) => {
                let mask = if prefix == 0 {
                    0
                } else {
                    !0_u128 << (128 - prefix)
                };
                (u128::from(v6) & mask) == network
            }
            _ => false,
        }
    }
}

impl FromStr for IpCidr {
    type Err = AuthError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let trimmed = raw.trim();
        let (addr_str, prefix_str) = match trimmed.split_once('/') {
            Some((a, p)) => (a, Some(p)),
            None => (trimmed, None),
        };
        if let Ok(v4) = addr_str.parse::<Ipv4Addr>() {
            let prefix = match prefix_str {
                Some(p) => p
                    .parse::<u8>()
                    .ok()
                    .filter(|&n| n <= 32)
                    .ok_or_else(|| AuthError::InvalidCidr(raw.to_string()))?,
                None => 32,
            };
            let mask = if prefix == 0 {
                0
            } else {
                !0_u32 << (32 - prefix)
            };
            return Ok(Self::V4 {
                network: u32::from(v4) & mask,
                prefix,
            });
        }
        if let Ok(v6) = addr_str.parse::<Ipv6Addr>() {
            let prefix = match prefix_str {
                Some(p) => p
                    .parse::<u8>()
                    .ok()
                    .filter(|&n| n <= 128)
                    .ok_or_else(|| AuthError::InvalidCidr(raw.to_string()))?,
                None => 128,
            };
            let mask = if prefix == 0 {
                0
            } else {
                !0_u128 << (128 - prefix)
            };
            return Ok(Self::V6 {
                network: u128::from(v6) & mask,
                prefix,
            });
        }
        Err(AuthError::InvalidCidr(raw.to_string()))
    }
}

/// Resolve the effective client IP from `peer_ip` and optional `X-Forwarded-For` header.
/// `X-Forwarded-For` is ONLY honored when `peer_ip` matches at least one configured trusted proxy CIDR.
#[must_use]
pub fn resolve_client_ip(
    peer_ip: IpAddr,
    x_forwarded_for: Option<&str>,
    trusted_proxies: &[IpCidr],
) -> IpAddr {
    if trusted_proxies.iter().any(|cidr| cidr.contains(peer_ip))
        && let Some(xff) = x_forwarded_for
        && let Some(first) = xff.split(',').next()
        && let Ok(parsed) = first.trim().parse::<IpAddr>()
    {
        return parsed;
    }
    peer_ip
}

/// Validate a gateway key name.
fn validate_key_name(name: &str) -> Result<(), AuthError> {
    if name.is_empty()
        || name.len() > 48
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err(AuthError::InvalidName(name.to_string()));
    }
    Ok(())
}

/// Compute lowercase hex SHA-256 of `plaintext`.
#[must_use]
pub fn sha256_hex(plaintext: &str) -> String {
    let digest = Sha256::digest(plaintext.as_bytes());
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Constant-time byte-slice equality comparison.
#[must_use]
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn generate_raw_key() -> Result<String, AuthError> {
    let mut bytes = [0_u8; 24];
    getrandom::fill(&mut bytes).map_err(|e| AuthError::Entropy(e.to_string()))?;
    let mut out = String::with_capacity(KEY_PREFIX.len() + 48);
    out.push_str(KEY_PREFIX);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

/// Load all persisted key records from `backend`.
pub fn load_records(backend: &dyn SecretBackend) -> Result<Vec<ApiKeyRecord>, AuthError> {
    let Some(raw) = backend.get(GATEWAY_KEYS_ACCOUNT)? else {
        return Ok(Vec::new());
    };
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str(&raw).map_err(|_| AuthError::CorruptRegistry)
}

fn save_records(backend: &dyn SecretBackend, records: &[ApiKeyRecord]) -> Result<(), AuthError> {
    let json = serde_json::to_string(records).map_err(|_| AuthError::CorruptRegistry)?;
    backend.set(GATEWAY_KEYS_ACCOUNT, &json)?;
    Ok(())
}

/// Create a new scoped API key and store its SHA-256 hash in `backend`.
pub fn create_key(
    backend: &dyn SecretBackend,
    name: &str,
    scope: ApiKeyScope,
    broker_profile: Option<String>,
    rate_limit_rps: u32,
) -> Result<CreatedKey, AuthError> {
    validate_key_name(name)?;
    let mut records = load_records(backend)?;
    if records.iter().any(|r| r.name == name) {
        return Err(AuthError::DuplicateName(name.to_string()));
    }
    let plaintext = generate_raw_key()?;
    let record = ApiKeyRecord {
        name: name.to_string(),
        sha256_hex: sha256_hex(&plaintext),
        scope,
        broker_profile,
        rate_limit_rps: if rate_limit_rps == 0 {
            20
        } else {
            rate_limit_rps
        },
        created_at: Utc::now(),
    };
    let summary = ApiKeySummary::from(&record);
    records.push(record);
    save_records(backend, &records)?;
    Ok(CreatedKey { summary, plaintext })
}

/// List non-secret summaries of all configured gateway keys.
pub fn list_keys(backend: &dyn SecretBackend) -> Result<Vec<ApiKeySummary>, AuthError> {
    Ok(load_records(backend)?
        .iter()
        .map(ApiKeySummary::from)
        .collect())
}

/// Revoke an API key by name.
pub fn revoke_key(backend: &dyn SecretBackend, name: &str) -> Result<(), AuthError> {
    let mut records = load_records(backend)?;
    let before = records.len();
    records.retain(|r| r.name != name);
    if records.len() == before {
        return Err(AuthError::NotFound(name.to_string()));
    }
    save_records(backend, &records)
}

struct TokenBucket {
    tokens: f64,
    capacity: f64,
    refill_per_sec: f64,
    last_refill: Instant,
}

impl TokenBucket {
    fn new(rps: u32) -> Self {
        let rate = f64::from(rps.max(1));
        Self {
            tokens: rate,
            capacity: rate,
            refill_per_sec: rate,
            last_refill: Instant::now(),
        }
    }

    fn take(&mut self) -> bool {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.last_refill = now;
        self.tokens = (self.tokens + elapsed * self.refill_per_sec).min(self.capacity);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Verification outcome for an incoming request's API key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyOutcome {
    /// Key matched and is within rate limit.
    Ok(AuthIdentity),
    /// Key is missing or invalid.
    Unauthorized,
    /// Key is valid but exceeded its per-second rate limit.
    RateLimited { key_name: String },
}

/// Runtime authenticator holding loaded key hashes and per-key rate-limit buckets.
pub struct AuthManager {
    records: Mutex<BTreeMap<String, ApiKeyRecord>>,
    buckets: Mutex<HashMap<String, TokenBucket>>,
    trusted_proxies: Vec<IpCidr>,
}

impl AuthManager {
    /// Build an `AuthManager` from pre-loaded key records and trusted proxy CIDRs.
    #[must_use]
    pub fn from_records(records: Vec<ApiKeyRecord>, trusted_proxies: Vec<IpCidr>) -> Arc<Self> {
        let map = records
            .into_iter()
            .map(|r| (r.name.clone(), r))
            .collect::<BTreeMap<_, _>>();
        Arc::new(Self {
            records: Mutex::new(map),
            buckets: Mutex::new(HashMap::new()),
            trusted_proxies,
        })
    }

    /// Load an `AuthManager` directly from `backend`.
    pub fn from_backend(
        backend: &dyn SecretBackend,
        trusted_proxies: Vec<IpCidr>,
    ) -> Result<Arc<Self>, AuthError> {
        let records = load_records(backend)?;
        Ok(Self::from_records(records, trusted_proxies))
    }

    /// Trusted proxy CIDR list.
    #[must_use]
    pub fn trusted_proxies(&self) -> &[IpCidr] {
        &self.trusted_proxies
    }

    /// Number of loaded API keys.
    #[must_use]
    pub fn key_count(&self) -> usize {
        self.records.lock().map(|g| g.len()).unwrap_or(0)
    }

    /// Verify `candidate` in constant time across all stored digests and enforce rate limit.
    #[must_use]
    pub fn verify(&self, candidate: &str) -> VerifyOutcome {
        if candidate.trim().is_empty() {
            return VerifyOutcome::Unauthorized;
        }
        let digest = sha256_hex(candidate.trim());
        let digest_bytes = digest.as_bytes();

        let matched: Option<ApiKeyRecord> = {
            let guard = match self.records.lock() {
                Ok(g) => g,
                Err(_) => return VerifyOutcome::Unauthorized,
            };
            let mut found = None;
            for rec in guard.values() {
                if constant_time_eq(rec.sha256_hex.as_bytes(), digest_bytes) {
                    found = Some(rec.clone());
                }
            }
            found
        };

        let Some(rec) = matched else {
            return VerifyOutcome::Unauthorized;
        };

        let allowed = {
            let mut buckets = match self.buckets.lock() {
                Ok(g) => g,
                Err(_) => return VerifyOutcome::Unauthorized,
            };
            buckets
                .entry(rec.name.clone())
                .or_insert_with(|| TokenBucket::new(rec.rate_limit_rps))
                .take()
        };

        if !allowed {
            return VerifyOutcome::RateLimited { key_name: rec.name };
        }

        VerifyOutcome::Ok(AuthIdentity {
            key_name: rec.name,
            scope: rec.scope,
            broker_profile: rec.broker_profile,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stockwise_venues::MemoryKeyring;

    #[test]
    fn create_list_verify_and_revoke_keys_in_keyring() {
        let keyring = MemoryKeyring::new();
        let created = create_key(
            &keyring,
            "tv-bot",
            ApiKeyScope::Paper,
            Some("dhan_swing".to_string()),
            10,
        )
        .unwrap();
        assert!(created.plaintext.starts_with(KEY_PREFIX));
        assert_eq!(created.summary.scope, ApiKeyScope::Paper);
        assert_eq!(
            created.summary.broker_profile.as_deref(),
            Some("dhan_swing")
        );

        let listed = list_keys(&keyring).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "tv-bot");

        let auth = AuthManager::from_backend(&keyring, vec![]).unwrap();
        match auth.verify(&created.plaintext) {
            VerifyOutcome::Ok(id) => {
                assert_eq!(id.key_name, "tv-bot");
                assert_eq!(id.scope, ApiKeyScope::Paper);
                assert_eq!(id.broker_profile.as_deref(), Some("dhan_swing"));
            }
            other => panic!("expected Ok, got {other:?}"),
        }
        assert_eq!(auth.verify("wrong-key"), VerifyOutcome::Unauthorized);

        revoke_key(&keyring, "tv-bot").unwrap();
        assert!(list_keys(&keyring).unwrap().is_empty());
    }

    #[test]
    fn rate_limit_blocks_burst_beyond_rps() {
        let keyring = MemoryKeyring::new();
        let created = create_key(&keyring, "tight", ApiKeyScope::Read, None, 2).unwrap();
        let auth = AuthManager::from_backend(&keyring, vec![]).unwrap();
        assert!(matches!(
            auth.verify(&created.plaintext),
            VerifyOutcome::Ok(_)
        ));
        assert!(matches!(
            auth.verify(&created.plaintext),
            VerifyOutcome::Ok(_)
        ));
        assert_eq!(
            auth.verify(&created.plaintext),
            VerifyOutcome::RateLimited {
                key_name: "tight".to_string()
            }
        );
    }

    #[test]
    fn trusted_proxy_cidr_controls_x_forwarded_for() {
        let peer: IpAddr = "172.17.0.1".parse().unwrap();
        let real: IpAddr = "203.0.113.42".parse().unwrap();
        // Without trust-proxy, X-Forwarded-For is ignored.
        assert_eq!(resolve_client_ip(peer, Some("203.0.113.42"), &[]), peer);
        // With matching CIDR, X-Forwarded-For is honored.
        let cidr: IpCidr = "172.17.0.0/16".parse().unwrap();
        assert_eq!(
            resolve_client_ip(peer, Some("203.0.113.42, 172.17.0.1"), &[cidr]),
            real
        );
        // Non-matching peer still ignores X-Forwarded-For.
        let untrusted: IpAddr = "198.51.100.7".parse().unwrap();
        assert_eq!(
            resolve_client_ip(untrusted, Some("203.0.113.42"), &[cidr]),
            untrusted
        );
    }
}
