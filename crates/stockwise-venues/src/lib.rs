//! Multi-venue `MarketFeed` and `ExecutionVenue` traits, OS keyring secrets, and connectors.

pub mod brokers;
pub mod feeds;
pub mod history;
pub mod http;
pub mod instruments;
pub mod secrets;
pub mod session;
pub mod traits;
pub mod waiting;

pub use brokers::{
    AlpacaCredentials, AlpacaVenue, AngelCredentials, AngelVenue, DhanCredentials, DhanVenue,
    FyersCredentials, FyersVenue, IbkrConfig, IbkrVenue, UpstoxCredentials, UpstoxVenue,
    VenueMetadata, ZerodhaCredentials, ZerodhaVenue, build_venue_catalog, kite_checksum,
    load_credentials, open_execution_venue,
};
pub use feeds::{
    BinanceFeed, CoinbaseFeed, KeylessRouter, LiveConfig, LiveFeed, MIN_POLL_INTERVAL, Source,
    SymbolState, SymbolStatus, YahooFeed, ensure_bookable, ensure_supported, quote_currency_known,
    route_venue,
};
pub use http::{USER_AGENT, build_http_client, sha256_hex};
pub use secrets::{
    MemoryKeyring, OsKeyring, PLACEHOLDER_PREFIX, SERVICE, Secret, SecretBackend, SecretError,
    is_real, venue_account_key,
};
pub use session::{Login, LoginState};
pub use traits::{ExecutionVenue, MarketFeed, ReconnectPolicy, VenueError};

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
