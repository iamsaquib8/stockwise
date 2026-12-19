//! Multi-venue `MarketFeed` and `ExecutionVenue` traits, OS keyring secrets, and connectors.

pub mod secrets;
pub mod traits;

pub use secrets::{
    MemoryKeyring, OsKeyring, PLACEHOLDER_PREFIX, SERVICE, Secret, SecretBackend, SecretError,
    is_real,
};
pub use traits::{ExecutionVenue, MarketFeed};

/// Crate identifier used during workspace initialization checks.
pub const CRATE_NAME: &str = env!("CARGO_PKG_NAME");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn venues_links_core() {
        assert_eq!(CRATE_NAME, "stockwise-venues");
        assert_eq!(stockwise_types::CRATE_NAME, "stockwise-types");
        assert_eq!(stockwise_bus::CRATE_NAME, "stockwise-bus");
    }
}
