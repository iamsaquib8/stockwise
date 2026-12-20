//! Interactive Brokers TWS / IB Gateway pure-Rust native TCP socket protocol framing.

use crate::traits::{ExecutionVenue, VenueError};
use async_trait::async_trait;
use serde::Deserialize;
use std::fmt;
use std::time::Duration;
use stockwise_types::{ExecutionEvent, Money, OrderIntent, OrderType, Position, Side, TimeInForce};
use tokio::net::TcpStream;
use tokio::time::timeout;

/// Default TWS / IB Gateway paper trading TCP port.
pub const PAPER_PORT: u16 = 7497;

/// Default TWS / IB Gateway live trading TCP port.
pub const LIVE_PORT: u16 = 7496;

/// Default TWS handshake protocol version string.
pub const HANDSHAKE_PREFIX: &[u8] = b"API\0";

/// Default supported server version range advertised during handshake.
pub const DEFAULT_VERSION_RANGE: &str = "v100..176";

/// Outgoing TWS API message ID for `placeOrder`.
pub const MSG_PLACE_ORDER: &str = "3";
/// Outgoing TWS API message ID for `cancelOrder`.
pub const MSG_CANCEL_ORDER: &str = "4";
/// Outgoing TWS API message ID for `reqPositions`.
pub const MSG_REQ_POSITIONS: &str = "61";
/// Outgoing TWS API message ID for `reqAccountSummary`.
pub const MSG_REQ_ACCOUNT_SUMMARY: &str = "62";

/// Optional TWS / IB Gateway connection settings stored in the keyring under `venue:ibkr`.
#[derive(Clone, Deserialize)]
pub struct IbkrConfig {
    /// TWS / IB Gateway host (typically `"127.0.0.1"`).
    #[serde(default = "default_host")]
    pub host: String,
    /// Optional explicit port override (defaults to `7497` paper / `7496` live).
    pub port: Option<u16>,
    /// IB API client ID (`>= 0`).
    #[serde(default)]
    pub client_id: u32,
}

fn default_host() -> String {
    "127.0.0.1".to_string()
}

impl fmt::Debug for IbkrConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IbkrConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("client_id", &self.client_id)
            .finish()
    }
}

/// Encode a raw payload as a 4-byte big-endian length-prefixed TWS frame.
pub fn encode_frame(payload: &[u8]) -> Result<Vec<u8>, VenueError> {
    let len = u32::try_from(payload.len())
        .map_err(|_| VenueError::Parse("IBKR frame payload exceeds u32 length".to_string()))?;
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

/// Decode one 4-byte big-endian length-prefixed TWS frame from `buf`.
/// Returns `(payload, bytes_consumed)`.
pub fn decode_frame(buf: &[u8]) -> Result<(Vec<u8>, usize), VenueError> {
    if buf.len() < 4 {
        return Err(VenueError::Parse(
            "IBKR frame truncated: fewer than 4 length bytes".to_string(),
        ));
    }
    let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    let total = 4_usize
        .checked_add(len)
        .ok_or_else(|| VenueError::Parse("IBKR frame length overflow".to_string()))?;
    if buf.len() < total {
        return Err(VenueError::Parse(format!(
            "IBKR frame truncated: expected {total} bytes, got {}",
            buf.len()
        )));
    }
    Ok((buf[4..total].to_vec(), total))
}

/// Encode NUL-delimited TWS protocol fields.
#[must_use]
pub fn encode_nul_fields(fields: &[String]) -> Vec<u8> {
    let mut out = Vec::new();
    for field in fields {
        out.extend_from_slice(field.as_bytes());
        out.push(0);
    }
    out
}

/// Decode NUL-delimited TWS protocol fields (dropping trailing empty byte after final `\0`).
#[must_use]
pub fn decode_nul_fields(payload: &[u8]) -> Vec<String> {
    let trimmed = payload.strip_suffix(&[0]).unwrap_or(payload);
    if trimmed.is_empty() {
        return Vec::new();
    }
    trimmed
        .split(|&b| b == 0)
        .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
        .collect()
}

/// Build the TWS client handshake message: `b"API\0"` followed by length-prefixed `v{min}..{max}`.
pub fn build_handshake(min_version: u32, max_version: u32) -> Result<Vec<u8>, VenueError> {
    let version_tag = format!("v{min_version}..{max_version}");
    let framed = encode_frame(version_tag.as_bytes())?;
    let mut out = Vec::with_capacity(HANDSHAKE_PREFIX.len() + framed.len());
    out.extend_from_slice(HANDSHAKE_PREFIX);
    out.extend_from_slice(&framed);
    Ok(out)
}

/// Build the canonical `API\0` + framed `v100..176` handshake message.
pub fn build_default_handshake() -> Result<Vec<u8>, VenueError> {
    build_handshake(100, 176)
}

/// Build NUL-delimited field list for TWS `placeOrder` (message ID `3`).
pub fn build_place_order_fields(
    order_id: i64,
    intent: &OrderIntent,
) -> Result<Vec<String>, VenueError> {
    intent.validate().map_err(|e| VenueError::Rejected {
        venue: "ibkr".into(),
        reason: e.to_string(),
    })?;
    let OrderIntent::Submit {
        client_order_id,
        instrument,
        side,
        qty,
        order_type,
        tif,
    } = intent
    else {
        return Err(VenueError::Unsupported(
            "ibkr placeOrder expects OrderIntent::Submit".to_string(),
        ));
    };

    let action = match side {
        Side::Buy => "BUY",
        Side::Sell => "SELL",
    };
    let (ord_type, lmt_price, aux_price) = match order_type {
        OrderType::Market => ("MKT", String::new(), String::new()),
        OrderType::Limit { price } => ("LMT", price.as_decimal().to_string(), String::new()),
        OrderType::Stop { trigger } => ("STP", String::new(), trigger.as_decimal().to_string()),
        OrderType::StopLimit { trigger, limit } => (
            "STP LMT",
            limit.as_decimal().to_string(),
            trigger.as_decimal().to_string(),
        ),
    };
    let tif_str = match tif {
        TimeInForce::Day => "DAY",
        TimeInForce::Gtc => "GTC",
        TimeInForce::Ioc => "IOC",
        TimeInForce::Fok => "FOK",
    };

    Ok(vec![
        MSG_PLACE_ORDER.to_string(),
        order_id.to_string(),
        // Contract fields (conId, symbol, secType, exchange, currency)
        "0".to_string(),
        instrument.symbol().to_string(),
        "STK".to_string(),
        "SMART".to_string(),
        "USD".to_string(),
        // Order fields
        action.to_string(),
        qty.as_decimal().to_string(),
        ord_type.to_string(),
        lmt_price,
        aux_price,
        tif_str.to_string(),
        client_order_id.clone(),
    ])
}

/// Build NUL-delimited field list for TWS `cancelOrder` (message ID `4`).
#[must_use]
pub fn build_cancel_order_fields(order_id: i64) -> Vec<String> {
    vec![
        MSG_CANCEL_ORDER.to_string(),
        "1".to_string(),
        order_id.to_string(),
        String::new(), // manualOrderCancelTime
    ]
}

/// Build NUL-delimited field list for TWS `reqPositions` (message ID `61`).
#[must_use]
pub fn build_req_positions_fields() -> Vec<String> {
    vec![MSG_REQ_POSITIONS.to_string(), "1".to_string()]
}

/// Interactive Brokers native TWS / IB Gateway execution venue.
#[derive(Debug, Clone)]
pub struct IbkrVenue {
    host: String,
    port: u16,
    client_id: u32,
    paper: bool,
    connect_timeout: Duration,
}

impl IbkrVenue {
    /// Construct an IBKR venue from config and paper/live flag.
    #[must_use]
    pub fn from_config(config: IbkrConfig, paper: bool) -> Self {
        let port = config
            .port
            .unwrap_or(if paper { PAPER_PORT } else { LIVE_PORT });
        Self {
            host: config.host,
            port,
            client_id: config.client_id,
            paper,
            connect_timeout: Duration::from_secs(2),
        }
    }

    /// Construct an IBKR venue targeting `127.0.0.1` on the standard paper (`7497`) or live (`7496`) port.
    #[must_use]
    pub fn localhost(paper: bool) -> Self {
        Self::from_config(
            IbkrConfig {
                host: default_host(),
                port: None,
                client_id: 1,
            },
            paper,
        )
    }

    /// Target host.
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Target TCP port.
    #[must_use]
    pub const fn port(&self) -> u16 {
        self.port
    }

    /// Configured TWS API client ID.
    #[must_use]
    pub const fn client_id(&self) -> u32 {
        self.client_id
    }

    /// Whether this venue targets paper trading (`7497`).
    #[must_use]
    pub const fn is_paper(&self) -> bool {
        self.paper
    }

    async fn connect(&self) -> Result<TcpStream, VenueError> {
        let addr = format!("{}:{}", self.host, self.port);
        match timeout(self.connect_timeout, TcpStream::connect(&addr)).await {
            Ok(Ok(stream)) => Ok(stream),
            Ok(Err(e)) => Err(VenueError::Disconnected(format!(
                "IBKR TWS/Gateway unreachable at {addr}: {e}"
            ))),
            Err(_) => Err(VenueError::Disconnected(format!(
                "IBKR TWS/Gateway connect timeout at {addr}"
            ))),
        }
    }
}

#[async_trait]
impl ExecutionVenue for IbkrVenue {
    fn id(&self) -> &str {
        "ibkr"
    }

    async fn submit(&self, intent: &OrderIntent) -> Result<ExecutionEvent, VenueError> {
        let _fields = build_place_order_fields(1, intent)?;
        let _stream = self.connect().await?;
        Err(VenueError::Unsupported(
            "IBKR live socket order dispatch requires an active TWS session handshake loop"
                .to_string(),
        ))
    }

    async fn cancel(&self, client_order_id: &str) -> Result<ExecutionEvent, VenueError> {
        let _ = client_order_id;
        let _stream = self.connect().await?;
        Err(VenueError::Unsupported(
            "IBKR live socket cancel requires an active TWS session handshake loop".to_string(),
        ))
    }

    async fn positions(&self) -> Result<Vec<Position>, VenueError> {
        let _stream = self.connect().await?;
        Err(VenueError::Unsupported(
            "IBKR live socket positions require an active TWS session handshake loop".to_string(),
        ))
    }

    async fn balances(&self) -> Result<Vec<Money>, VenueError> {
        let _stream = self.connect().await?;
        Err(VenueError::Unsupported(
            "IBKR live socket balances require an active TWS session handshake loop".to_string(),
        ))
    }
}
