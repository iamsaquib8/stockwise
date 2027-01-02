//! Keyless instant market-data feeds (Binance, Coinbase, Yahoo) and auto-router.

#[cfg(feature = "personal")]
pub mod amfi;
pub mod bhavcopy;
pub mod binance;
pub mod coinbase;
mod isin;
mod listing;
pub mod live;
pub mod massive;
pub mod router;
pub mod stream;
mod unit;
pub mod yahoo;
pub(crate) mod yahoo_stream;

#[cfg(feature = "personal")]
pub use amfi::{AMFI_ID, AMFI_NAV_URL, AMFI_VENUE, AmfiCatalog, AmfiFeed, AmfiScheme};
pub use binance::BinanceFeed;
pub use coinbase::CoinbaseFeed;
pub use isin::IndianListing;
pub use listing::Listing;
pub use live::{LiveConfig, LiveFeed, MIN_POLL_INTERVAL, Source, SymbolState, SymbolStatus};
pub use massive::{MassiveCredentials, MassiveFeed};
pub use router::{
    KeylessRouter, ensure_bookable, ensure_supported, quote_currency_known, route_venue,
    venue_label,
};
pub use stream::QuoteStream;
pub use yahoo::{SearchMatch, YahooFeed};
