//! Keyless instant market-data feeds (Binance, Coinbase, Yahoo) and auto-router.

pub mod binance;
pub mod coinbase;
pub mod router;
pub mod yahoo;

pub use binance::BinanceFeed;
pub use coinbase::CoinbaseFeed;
pub use router::{KeylessRouter, ensure_supported, route_venue};
pub use yahoo::YahooFeed;
