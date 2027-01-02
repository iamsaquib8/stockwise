//! Authenticated broker execution connectors, metadata catalog, and keyring loader.

pub mod alpaca;
mod alpaca_account;
pub mod angel;
pub mod dhan;
pub mod fyers;
pub mod groww;
pub mod ibkr;
pub mod openalgo;
pub mod upstox;
pub mod zerodha;

pub use alpaca::{AlpacaCredentials, AlpacaVenue};
pub use alpaca_account::{AccountOrder, AccountState, Holding};
pub use angel::{AngelCredentials, AngelVenue};
pub use dhan::{DhanCredentials, DhanVenue};
pub use fyers::{FyersCredentials, FyersVenue};
pub use groww::{
    GrowwCandle, GrowwCredentials, GrowwDepthLevel, GrowwHolding, GrowwInstrument, GrowwMargin,
    GrowwOhlc, GrowwPosition, GrowwQuote, GrowwVenue,
};
pub use ibkr::{IbkrConfig, IbkrVenue};
pub use openalgo::{
    OpenAlgoCredentials, OpenAlgoHolding, OpenAlgoOrder, OpenAlgoOrderStatus, OpenAlgoPosition,
    OpenAlgoVenue, server_url as openalgo_server_url,
};
pub use upstox::{UpstoxCredentials, UpstoxVenue};
pub use zerodha::{ZerodhaCredentials, ZerodhaVenue, kite_checksum};

use crate::secrets::{SecretBackend, venue_account_key};
use crate::traits::{ExecutionVenue, VenueError};
use serde::Serialize;
use serde::de::DeserializeOwned;
use stockwise_types::Qty;

/// Validate that `qty` is a strictly positive whole-share integer for Indian cash equities
/// (`NSE`/`BSE`), returning it as `i64`.
pub(crate) fn checked_integer_qty(venue: &str, qty: &Qty) -> Result<i64, VenueError> {
    let normalized = qty.as_decimal().normalize();
    let value = if normalized.is_integer() {
        normalized.to_string().parse::<i64>().ok()
    } else {
        None
    };
    match value {
        Some(n) if n > 0 => Ok(n),
        _ => Err(VenueError::Rejected {
            venue: venue.to_string(),
            reason: format!(
                "{venue} quantity must be a positive integer, got {}",
                qty.as_decimal()
            ),
        }),
    }
}

/// Static capability metadata describing a supported StockWise venue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VenueMetadata {
    /// Canonical lowercase venue identifier.
    pub id: &'static str,
    /// Human-readable display name.
    pub name: &'static str,
    /// Primary market coverage (e.g. `"crypto"`, `"us"`, `"india"`, `"global"`).
    pub market: &'static str,
    /// Whether this venue provides market-data feeds.
    pub supports_market_data: bool,
    /// Whether this venue supports authenticated order execution.
    pub supports_execution: bool,
    /// Whether this venue supports a sandbox / paper-trading mode.
    pub supports_paper: bool,
    /// Whether credentials in the OS keyring are required.
    pub requires_auth: bool,
    /// Default production API endpoint or socket hint.
    pub default_endpoint: &'static str,
}

/// Return capability metadata for all 12 StockWise venues.
#[must_use]
pub fn build_venue_catalog() -> Vec<VenueMetadata> {
    vec![
        VenueMetadata {
            id: "keyless_quotes",
            name: "Keyless Multi-Market Router",
            market: "global",
            supports_market_data: true,
            supports_execution: false,
            supports_paper: false,
            requires_auth: false,
            default_endpoint: "auto (binance/coinbase/yahoo)",
        },
        VenueMetadata {
            id: "binance",
            name: "Binance Spot",
            market: "crypto",
            supports_market_data: true,
            supports_execution: false,
            supports_paper: false,
            requires_auth: false,
            default_endpoint: crate::feeds::binance::DEFAULT_BASE_URL,
        },
        VenueMetadata {
            id: "coinbase",
            name: "Coinbase Exchange",
            market: "crypto",
            supports_market_data: true,
            supports_execution: false,
            supports_paper: false,
            requires_auth: false,
            default_endpoint: crate::feeds::coinbase::DEFAULT_BASE_URL,
        },
        VenueMetadata {
            id: "alpaca",
            name: "Alpaca Markets",
            market: "us",
            supports_market_data: false,
            supports_execution: true,
            supports_paper: true,
            requires_auth: true,
            default_endpoint: alpaca::PAPER_BASE_URL,
        },
        VenueMetadata {
            id: "ibkr",
            name: "Interactive Brokers (TWS / Gateway)",
            market: "global",
            supports_market_data: false,
            supports_execution: true,
            supports_paper: true,
            requires_auth: true,
            default_endpoint: "127.0.0.1:7497",
        },
        VenueMetadata {
            id: "zerodha",
            name: "Zerodha Kite Connect v3",
            market: "india",
            supports_market_data: false,
            supports_execution: true,
            supports_paper: false,
            requires_auth: true,
            default_endpoint: zerodha::DEFAULT_BASE_URL,
        },
        VenueMetadata {
            id: "angel",
            name: "Angel One SmartAPI",
            market: "india",
            supports_market_data: false,
            supports_execution: true,
            supports_paper: false,
            requires_auth: true,
            default_endpoint: angel::DEFAULT_BASE_URL,
        },
        VenueMetadata {
            id: "upstox",
            name: "Upstox API v2",
            market: "india",
            supports_market_data: false,
            supports_execution: true,
            supports_paper: false,
            requires_auth: true,
            default_endpoint: upstox::DEFAULT_BASE_URL,
        },
        VenueMetadata {
            id: "dhan",
            name: "Dhan API v2",
            market: "india",
            supports_market_data: false,
            supports_execution: true,
            supports_paper: false,
            requires_auth: true,
            default_endpoint: dhan::DEFAULT_BASE_URL,
        },
        VenueMetadata {
            id: "fyers",
            name: "Fyers API v3",
            market: "india",
            supports_market_data: false,
            supports_execution: true,
            supports_paper: false,
            requires_auth: true,
            default_endpoint: fyers::DEFAULT_BASE_URL,
        },
        VenueMetadata {
            id: "groww",
            name: "Groww Trade API v1",
            market: "india",
            supports_market_data: true,
            supports_execution: true,
            supports_paper: false,
            requires_auth: true,
            default_endpoint: groww::DEFAULT_BASE_URL,
        },
        VenueMetadata {
            id: "openalgo",
            name: "OpenAlgo (your own server)",
            market: "india",
            supports_market_data: false,
            supports_execution: false,
            supports_paper: false,
            requires_auth: true,
            default_endpoint: "your server ([brokers.openalgo] url)",
        },
    ]
}

/// Load and deserialize a venue credential JSON blob from `backend` under `venue:{id}`.
pub fn load_credentials<T: DeserializeOwned>(
    venue_id: &str,
    backend: &dyn SecretBackend,
) -> Result<T, VenueError> {
    let key = venue_account_key(venue_id);
    let Some(raw) = backend.get(&key)? else {
        return Err(VenueError::AuthMissing(venue_id.to_string()));
    };
    if raw.trim().is_empty() {
        return Err(VenueError::AuthMissing(venue_id.to_string()));
    }
    // Never include raw credential JSON in parse errors.
    serde_json::from_str(&raw)
        .map_err(|_| VenueError::Parse(format!("invalid credential JSON for venue '{venue_id}'")))
}

fn reject_paper(id: &str, paper: bool) -> Result<(), VenueError> {
    if paper {
        return Err(VenueError::Unsupported(format!(
            "execution venue '{id}' does not support paper trading"
        )));
    }
    Ok(())
}

/// Open an authenticated [`ExecutionVenue`] by identifier using credentials stored in `backend`.
pub fn open_execution_venue(
    id: &str,
    backend: &dyn SecretBackend,
    paper: bool,
) -> Result<Box<dyn ExecutionVenue>, VenueError> {
    match id.trim().to_ascii_lowercase().as_str() {
        "alpaca" if !paper => Err(VenueError::Unsupported(
            "an Alpaca account with real money is not supported; StockWise only uses an Alpaca practice account"
                .to_string(),
        )),
        "alpaca" => {
            let creds: AlpacaCredentials = load_credentials("alpaca", backend)?;
            Ok(Box::new(AlpacaVenue::new(creds)?))
        }
        "ibkr" => {
            let cfg: IbkrConfig = load_credentials("ibkr", backend)?;
            Ok(Box::new(IbkrVenue::from_config(cfg, paper)))
        }
        "zerodha" => {
            reject_paper("zerodha", paper)?;
            let creds: ZerodhaCredentials = load_credentials("zerodha", backend)?;
            Ok(Box::new(ZerodhaVenue::new(creds)?))
        }
        "angel" => {
            reject_paper("angel", paper)?;
            let creds: AngelCredentials = load_credentials("angel", backend)?;
            Ok(Box::new(AngelVenue::new(creds)?))
        }
        "upstox" => {
            reject_paper("upstox", paper)?;
            let creds: UpstoxCredentials = load_credentials("upstox", backend)?;
            Ok(Box::new(UpstoxVenue::new(creds)?))
        }
        "dhan" => {
            reject_paper("dhan", paper)?;
            let creds: DhanCredentials = load_credentials("dhan", backend)?;
            Ok(Box::new(DhanVenue::new(creds)?))
        }
        "fyers" => {
            reject_paper("fyers", paper)?;
            let creds: FyersCredentials = load_credentials("fyers", backend)?;
            Ok(Box::new(FyersVenue::new(creds)?))
        }
        "groww" => {
            reject_paper("groww", paper)?;
            let creds: GrowwCredentials = load_credentials("groww", backend)?;
            Ok(Box::new(GrowwVenue::new(creds)?))
        }
        "openalgo" => {
            reject_paper("openalgo", paper)?;
            let creds: OpenAlgoCredentials = load_credentials("openalgo", backend)?;
            Ok(Box::new(OpenAlgoVenue::new(creds)?))
        }
        other => Err(VenueError::Unsupported(format!(
            "execution venue '{other}' is not supported"
        ))),
    }
}
