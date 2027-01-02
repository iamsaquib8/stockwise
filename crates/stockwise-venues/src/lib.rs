//! Multi-venue `MarketFeed` and `ExecutionVenue` traits, OS keyring secrets, and connectors.

pub mod backup;
pub mod broker_quotes;
pub mod brokers;
mod currency;
pub mod edgar;
pub mod feeds;
pub mod frames;
pub mod history;
pub mod http;
pub mod instruments;
pub mod look;
pub mod references;
pub mod risk;
pub mod secrets;
pub mod session;
pub mod sources;
pub mod splits;
pub mod symbols;
pub mod traits;
pub mod waiting;

pub use backup::{Backup, Instead};
pub use broker_quotes::{BrokerQuotes, Quoted};
pub use brokers::{
    AccountOrder, AccountState, AlpacaCredentials, AlpacaVenue, AngelCredentials, AngelVenue,
    DhanCredentials, DhanVenue, FyersCredentials, FyersVenue, Holding, IbkrConfig, IbkrVenue,
    OpenAlgoCredentials, OpenAlgoHolding, OpenAlgoOrder, OpenAlgoOrderStatus, OpenAlgoPosition,
    OpenAlgoVenue, UpstoxCredentials, UpstoxVenue, VenueMetadata, ZerodhaCredentials, ZerodhaVenue,
    build_venue_catalog, kite_checksum, load_credentials, open_execution_venue,
    openalgo_server_url,
};
pub use currency::with_currency;
#[cfg(feature = "personal")]
pub use feeds::{
    AMFI_HISTORY_URL, AMFI_ID, AMFI_NAV_URL, AMFI_VENUE, AmfiCatalog, AmfiFeed, AmfiScheme,
    MAX_HISTORY_CHUNK_DAYS, MISSING_WEEKDAYS_LABEL, NavCoverage, NavHistoryStats, NavPoint,
    ParsedNavHistory, SeriesKind, chunk_date_ranges, last_expected_publish_date, missing_weekdays,
    nav_coverage_from_bars, nav_series_kind_from_bars, parse_nav_history,
};
pub use feeds::{
    BinanceFeed, CoinbaseFeed, IndianListing, KeylessRouter, Listing, LiveConfig, LiveFeed,
    MIN_POLL_INTERVAL, MassiveCredentials, MassiveFeed, SearchMatch, Source, SymbolState,
    SymbolStatus, YahooFeed, ensure_bookable, ensure_supported, quote_currency_known, route_venue,
    venue_label,
};
pub use frames::TimeFrame;
pub use http::{USER_AGENT, build_http_client, build_local_http_client, sha256_hex};
pub use secrets::{
    MemoryKeyring, OsKeyring, PLACEHOLDER_PREFIX, SERVICE, Secret, SecretBackend, SecretError,
    is_real, venue_account_key,
};
pub use session::{Login, LoginState};
pub use traits::{ExecutionVenue, History, MarketFeed, OddBar, ReconnectPolicy, VenueError};

/// A previous close is used only for prices this near the quote it came with, so one left over from
/// the session before is not.
const SAME_SESSION_NS: i64 = 2 * 3600 * 1_000_000_000;

/// `prev`, a close and the time of the quote it came with, if it belongs to the session of a price
/// made at `ts_ns`.
#[must_use]
pub fn close_for(
    ts_ns: i64,
    prev: Option<(stockwise_types::Price, i64)>,
) -> Option<stockwise_types::Price> {
    prev.filter(|(_, quoted_ns)| ts_ns.abs_diff(*quoted_ns) <= SAME_SESSION_NS.unsigned_abs())
        .map(|(close, _)| close)
}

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
