//! Keyless WebSocket quote streams for Yahoo (shares, ETFs, indices), Binance and Coinbase, with reconnect and backoff.
//!
//! [`QuoteStream`] only ever answers with a quote that just arrived on an open socket. For
//! anything else (still connecting, disconnected, quiet or unknown symbol) it answers `None`
//! and the caller polls the REST feed.

use crate::feeds::{binance, coinbase, ensure_supported, route_venue, yahoo, yahoo_stream};
use crate::http::{DEFAULT_CONNECT_TIMEOUT_SECS, now_ts_ns};
use crate::traits::{ReconnectPolicy, VenueError};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use stockwise_types::{InstrumentId, Tick};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_tungstenite::connect_async_with_config;
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};

/// Default Binance public market-stream endpoint.
pub const BINANCE_WS_URL: &str = "wss://stream.binance.com:9443/ws";

/// Default Coinbase Exchange public market-stream endpoint.
pub const COINBASE_WS_URL: &str = "wss://ws-feed.exchange.coinbase.com";

/// Default Yahoo Finance quote-stream endpoint, the unofficial one its website uses.
pub const YAHOO_WS_URL: &str = "wss://streamer.finance.yahoo.com/?version=2";

/// Oldest streamed crypto quote still reported as live.
const MAX_QUOTE_AGE: Duration = Duration::from_secs(5);

/// Oldest streamed Yahoo quote still reported as live. A traded share can be silent for over
/// ten seconds.
const YAHOO_MAX_QUOTE_AGE: Duration = Duration::from_secs(15);

/// No trade for this long means a shut or thin market, where polling hard gains nothing.
const QUIET_MARKET_NS: i64 = 60 * 1_000_000_000;

/// Longest silence before a socket counts as dead. Binance pings every 20 seconds and
/// Coinbase sends a heartbeat every second.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Yahoo pings every 30 seconds and may send nothing else, so allow one missed ping.
const YAHOO_IDLE_TIMEOUT: Duration = Duration::from_secs(70);

/// Session length that proves a connection healthy even when its symbols never traded.
/// Added to the idle timeout, so a socket that never sends anything still counts as failed.
const STABLE_MARGIN: Duration = Duration::from_secs(30);

/// Quote messages are under 1 KiB; refuse anything far larger.
const MAX_MESSAGE_BYTES: usize = 256 * 1024;

/// Slower first retry than [`ReconnectPolicy::default`], to stay inside the venues'
/// per-address connection limits.
pub(crate) const RECONNECT: ReconnectPolicy = ReconnectPolicy::new(1_000, 30_000, None);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamVenue {
    Yahoo,
    Binance,
    Coinbase,
}

impl StreamVenue {
    const fn id(self) -> &'static str {
        match self {
            Self::Yahoo => "yahoo",
            Self::Binance => "binance",
            Self::Coinbase => "coinbase",
        }
    }

    const fn idle_timeout(self) -> Duration {
        match self {
            Self::Yahoo => YAHOO_IDLE_TIMEOUT,
            Self::Binance | Self::Coinbase => IDLE_TIMEOUT,
        }
    }

    fn wire_symbol(self, instrument: &InstrumentId) -> String {
        match self {
            Self::Yahoo => yahoo::normalize_symbol(instrument),
            Self::Binance => binance::normalize_symbol(instrument),
            Self::Coinbase => coinbase::normalize_product_id(instrument),
        }
    }

    fn subscriptions(self, symbols: &BTreeSet<&str>) -> Vec<String> {
        match self {
            Self::Yahoo => vec![json!({"subscribe": symbols}).to_string()],
            Self::Binance => {
                let params: Vec<String> = symbols
                    .iter()
                    .map(|s| format!("{}@bookTicker", s.to_ascii_lowercase()))
                    .collect();
                vec![json!({"method": "SUBSCRIBE", "params": params, "id": 1}).to_string()]
            }
            // One request per product: Coinbase refuses a whole request over one unknown product.
            Self::Coinbase => symbols
                .iter()
                .map(|s| {
                    json!({
                        "type": "subscribe",
                        "product_ids": [s],
                        "channels": ["ticker", "heartbeat"],
                    })
                    .to_string()
                })
                .collect(),
        }
    }

    /// Symbol of a quote message, or `None` for acknowledgements and heartbeats.
    fn quote_symbol(self, text: &str) -> Result<Option<String>, VenueError> {
        let msg: Value = serde_json::from_str(text)
            .map_err(|e| VenueError::Parse(format!("{} stream: {e}", self.id())))?;
        let field = |name: &str| msg.get(name).and_then(Value::as_str);
        let symbol = match self {
            Self::Binance if msg.get("b").is_some() => field("s"),
            Self::Binance if msg.get("result").is_some() => return Ok(None),
            Self::Coinbase => match field("type") {
                Some("ticker") => field("product_id"),
                Some("subscriptions" | "heartbeat") => return Ok(None),
                Some("error") => {
                    return Err(VenueError::Rejected {
                        venue: self.id().to_string(),
                        reason: field("reason")
                            .or_else(|| field("message"))
                            .unwrap_or("no reason given")
                            .to_string(),
                    });
                }
                _ => None,
            },
            Self::Binance => None,
            // Yahoo messages are protobuf, read by `Worker::store_yahoo`.
            Self::Yahoo => return Ok(None),
        };
        symbol.map(|s| Some(s.to_string())).ok_or_else(|| {
            let start: String = text.chars().take(120).collect();
            VenueError::Parse(format!("{} stream: unexpected message {start}", self.id()))
        })
    }

    fn parse_quote(self, text: &str, instrument: &InstrumentId) -> Result<Tick, VenueError> {
        match self {
            Self::Yahoo => yahoo_stream::decode(text)?
                .tick(instrument)?
                .ok_or_else(|| VenueError::Parse("yahoo stream: imprecise price".to_string())),
            Self::Binance => binance::parse_quote_json(text, instrument, now_ts_ns()),
            Self::Coinbase => coinbase::parse_quote_json(text, instrument, now_ts_ns()),
        }
    }
}

/// What [`QuoteStream::start_sinking`] reports, in arrival order.
pub(crate) enum StreamEvent {
    /// A quote, with the venue's own timestamp when the message carries one.
    Tick(Tick, Option<String>),
    /// The socket is connected and subscribed for this symbol.
    Up(InstrumentId),
    /// The socket for this symbol failed, or could not be opened.
    Down(InstrumentId, String),
}

pub(crate) type Sink = Arc<dyn Fn(StreamEvent) + Send + Sync>;

#[derive(Debug, Default)]
struct Shared {
    quotes: BTreeMap<InstrumentId, (Instant, Tick)>,
    /// Yahoo symbols subscribed on a socket that is open now.
    listening: BTreeSet<InstrumentId>,
    /// Symbols whose streamed price lost digits, so only polls answer them.
    imprecise: BTreeSet<InstrumentId>,
    warnings: Vec<String>,
}

fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Background quote streams, one socket per venue. Dropping it closes them.
#[derive(Debug)]
pub struct QuoteStream {
    shared: Arc<Mutex<Shared>>,
    _tasks: JoinSet<()>,
}

impl QuoteStream {
    /// Start streaming `instruments`, each from the venue it routes to; unknown prefixes are
    /// ignored.
    /// Returns at once and connects in the background. Must be called inside a Tokio runtime.
    #[must_use]
    pub fn start(instruments: &[InstrumentId]) -> Self {
        Self::start_with(
            instruments,
            YAHOO_WS_URL,
            BINANCE_WS_URL,
            COINBASE_WS_URL,
            RECONNECT,
        )
    }

    /// [`QuoteStream::start`] with explicit endpoints and backoff.
    #[must_use]
    pub fn start_with(
        instruments: &[InstrumentId],
        yahoo_url: &str,
        binance_url: &str,
        coinbase_url: &str,
        policy: ReconnectPolicy,
    ) -> Self {
        let urls = [yahoo_url, binance_url, coinbase_url];
        Self::start_sinking(instruments, urls, policy, None)
    }

    /// [`QuoteStream::start_with`] that also reports ticks and outages to `sink`.
    pub(crate) fn start_sinking(
        instruments: &[InstrumentId],
        [yahoo_url, binance_url, coinbase_url]: [&str; 3],
        policy: ReconnectPolicy,
        sink: Option<Sink>,
    ) -> Self {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let mut tasks = JoinSet::new();
        for (venue, url) in [
            (StreamVenue::Yahoo, yahoo_url),
            (StreamVenue::Binance, binance_url),
            (StreamVenue::Coinbase, coinbase_url),
        ] {
            let targets: Vec<(String, InstrumentId)> = instruments
                .iter()
                // `KRAKEN:BTC-USD` routes by its symbol, so refuse unknown prefixes here too.
                .filter(|id| ensure_supported(id).is_ok() && route_venue(id) == venue.id())
                // Streamed prices do not name their unit, which could be pence. Polled ones do.
                .filter(|id| !id.currency_from_feed())
                .map(|id| (venue.wire_symbol(id), id.clone()))
                .collect();
            if !targets.is_empty() {
                let worker = Worker {
                    venue,
                    url: url.to_string(),
                    targets,
                    shared: Arc::clone(&shared),
                    warned_message: false,
                    sink: sink.clone(),
                };
                tasks.spawn(worker.run(policy));
            }
        }
        Self {
            shared,
            _tasks: tasks,
        }
    }

    /// Latest streamed quote, or `None` when no current one exists and the caller should poll.
    #[must_use]
    pub fn latest(&self, instrument: &InstrumentId) -> Option<Tick> {
        lock(&self.shared)
            .quotes
            .get(instrument)
            .filter(|(received, _)| {
                let max_age = match route_venue(instrument) {
                    "yahoo" => YAHOO_MAX_QUOTE_AGE,
                    _ => MAX_QUOTE_AGE,
                };
                received.elapsed() < max_age
            })
            .map(|(_, tick)| tick.clone())
    }

    /// Whether polling `instrument` can slow down: its Yahoo socket is open, and the newest
    /// quote anyone has (`newest_ts_ns`, market time) shows a quiet or shut market.
    pub(crate) fn may_rest(&self, instrument: &InstrumentId, newest_ts_ns: i64) -> bool {
        let shared = lock(&self.shared);
        shared.listening.contains(instrument)
            && !shared.imprecise.contains(instrument)
            && now_ts_ns().saturating_sub(newest_ts_ns) > QUIET_MARKET_NS
    }

    /// Take the warnings raised since the last call: one per outage, plus one per venue for
    /// refused subscriptions or unreadable messages.
    #[must_use]
    pub fn take_warnings(&self) -> Vec<String> {
        std::mem::take(&mut lock(&self.shared).warnings)
    }
}

struct Worker {
    venue: StreamVenue,
    url: String,
    targets: Vec<(String, InstrumentId)>,
    shared: Arc<Mutex<Shared>>,
    warned_message: bool,
    sink: Option<Sink>,
}

impl Worker {
    async fn run(mut self, policy: ReconnectPolicy) {
        let mut attempt = 0;
        let mut warned_outage = false;
        loop {
            let started = Instant::now();
            let mut got_quote = false;
            let err = self.session(&mut got_quote).await;
            {
                let mut shared = lock(&self.shared);
                for (_, id) in &self.targets {
                    shared.quotes.remove(id);
                    shared.listening.remove(id);
                }
            }
            if let Some(sink) = &self.sink {
                for (_, id) in &self.targets {
                    sink(StreamEvent::Down(id.clone(), err.to_string()));
                }
            }
            // Connecting alone does not reset the backoff: a server that accepts and then
            // hangs up would be retried at full speed. Quiet symbols count by session length.
            let stable = self.venue.idle_timeout() + STABLE_MARGIN;
            if got_quote || started.elapsed() >= stable {
                attempt = 0;
                warned_outage = false;
            } else if !warned_outage {
                warned_outage = true;
                self.warn(format!("no live stream, polling instead: {err}"));
            }
            if !policy.should_retry(attempt) {
                return;
            }
            tokio::time::sleep(policy.delay_for_attempt(attempt)).await;
            attempt = attempt.saturating_add(1);
        }
    }

    /// Connect, subscribe and store quotes until the socket fails; returns why it ended.
    async fn session(&mut self, got_quote: &mut bool) -> VenueError {
        let venue = self.venue.id();
        let closed = |e: &dyn std::fmt::Display| VenueError::Disconnected(format!("{venue}: {e}"));
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE_BYTES))
            .max_frame_size(Some(MAX_MESSAGE_BYTES));
        let connect = connect_async_with_config(self.url.as_str(), Some(config), false);
        let connect_timeout = Duration::from_secs(DEFAULT_CONNECT_TIMEOUT_SECS);
        let mut socket = match timeout(connect_timeout, connect).await {
            Ok(Ok((socket, _))) => socket,
            Ok(Err(e)) => return closed(&e),
            Err(_) => return VenueError::Timeout(format!("{venue}: connection timed out")),
        };
        let symbols: BTreeSet<&str> = self.targets.iter().map(|(s, _)| s.as_str()).collect();
        for request in self.venue.subscriptions(&symbols) {
            match timeout(connect_timeout, socket.send(Message::text(request))).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => return closed(&e),
                Err(_) => return VenueError::Timeout(format!("{venue}: subscribe timed out")),
            }
        }
        if self.venue == StreamVenue::Yahoo {
            let ids = self.targets.iter().map(|(_, id)| id.clone());
            lock(&self.shared).listening.extend(ids);
        }
        if let Some(sink) = &self.sink {
            for (_, id) in &self.targets {
                sink(StreamEvent::Up(id.clone()));
            }
        }
        let mut seen = BTreeSet::new();
        loop {
            let text = match timeout(self.venue.idle_timeout(), socket.next()).await {
                Ok(Some(Ok(Message::Text(text)))) => text,
                Ok(Some(Ok(Message::Close(_))) | None) => return closed(&"closed by server"),
                Ok(Some(Ok(_))) => continue,
                Ok(Some(Err(e))) => return closed(&e),
                Err(_) => return VenueError::Timeout(format!("{venue}: stream went silent")),
            };
            match self.store(&text, &mut seen) {
                Ok(stored) => *got_quote |= stored,
                // One bad message does not end the stream; the last good quote ages out.
                Err(e) if !self.warned_message => {
                    self.warned_message = true;
                    self.warn(format!("stream message skipped: {e}"));
                }
                Err(_) => {}
            }
        }
    }

    /// Store a quote message for every instrument it covers; `false` when it carried none.
    fn store(&self, text: &str, seen: &mut BTreeSet<String>) -> Result<bool, VenueError> {
        if self.venue == StreamVenue::Yahoo {
            return self.store_yahoo(text);
        }
        let Some(symbol) = self.venue.quote_symbol(text)? else {
            return Ok(false);
        };
        // Coinbase answers a subscription with the last trade and the bid/ask from that moment,
        // which can be hours old. Only the messages after it are live.
        if self.venue == StreamVenue::Coinbase && seen.insert(symbol.clone()) {
            return Ok(false);
        }
        // Coinbase stamps each match; Binance book tickers carry no time.
        let venue_time = self.sink.as_ref().and_then(|_| {
            let msg: Value = serde_json::from_str(text).ok()?;
            msg.get("time")?.as_str().map(str::to_string)
        });
        let mut stored = false;
        for (_, id) in self.targets.iter().filter(|(s, _)| *s == symbol) {
            let tick = self.venue.parse_quote(text, id)?;
            self.publish(tick, venue_time.clone());
            stored = true;
        }
        Ok(stored)
    }

    fn store_yahoo(&self, text: &str) -> Result<bool, VenueError> {
        let pricing = yahoo_stream::decode(text)?;
        let mut stored = false;
        for (_, id) in self.targets.iter().filter(|(s, _)| *s == pricing.symbol) {
            if let Some(tick) = pricing.tick(id)? {
                if !lock(&self.shared).imprecise.contains(id) {
                    self.publish(tick, None);
                    stored = true;
                }
                continue;
            }
            let mut shared = lock(&self.shared);
            shared.quotes.remove(id);
            if shared.imprecise.insert(id.clone()) {
                drop(shared);
                self.warn(format!(
                    "{id}: the streamed price is not precise enough, polling instead"
                ));
            }
        }
        Ok(stored)
    }

    fn publish(&self, tick: Tick, venue_time: Option<String>) {
        lock(&self.shared)
            .quotes
            .insert(tick.instrument.clone(), (Instant::now(), tick.clone()));
        if let Some(sink) = &self.sink {
            sink(StreamEvent::Tick(tick, venue_time));
        }
    }

    fn warn(&self, message: String) {
        lock(&self.shared)
            .warnings
            .push(format!("{}: {message}", self.venue.id()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::{WebSocketStream, accept_async};

    // Payload from the Binance spot API documentation.
    const BINANCE_TICK: &str = r#"{"u":400900217,"s":"BNBUSDT","b":"25.35190000","B":"31.21000000","a":"25.36520000","A":"40.66000000"}"#;
    // Recorded from the live Coinbase feed.
    const COINBASE_TICK: &str = r#"{"type":"ticker","sequence":41691134497,"product_id":"BTC-GBP","price":"35461.82","open_24h":"35231.57","volume_24h":"74.75521129","low_24h":"34781.18","high_24h":"35938.68","volume_30d":"3462.95741775","best_bid":"35443.79","best_bid_size":"0.01478412","best_ask":"35461.82","best_ask_size":"0.00018563","side":"buy","time":"2026-12-22T12:15:09.114009Z","trade_id":50291246,"last_size":"0.00001437"}"#;
    const COINBASE_HEARTBEAT: &str = r#"{"type":"heartbeat","last_trade_id":50291246,"product_id":"BTC-GBP","sequence":41691138272,"time":"2026-12-22T12:15:28.000000Z"}"#;
    const COINBASE_ERROR: &str = r#"{"type":"error","message":"Failed to subscribe","reason":"NOSUCH-USD is not a valid product"}"#;
    const UNUSED: &str = "ws://unused.invalid";
    const FAST: ReconnectPolicy = ReconnectPolicy::new(10, 40, None);

    fn id(raw: &str) -> InstrumentId {
        raw.parse().unwrap()
    }

    async fn server() -> (TcpListener, String) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        (listener, url)
    }

    /// Accept one client and return its socket with the first subscription it sent.
    async fn accept(listener: &TcpListener) -> (WebSocketStream<TcpStream>, Value) {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(tcp).await.unwrap();
        let request = ws.next().await.unwrap().unwrap().into_text().unwrap();
        (ws, serde_json::from_str(&request).unwrap())
    }

    async fn until<T>(mut check: impl FnMut() -> Option<T>) -> T {
        timeout(Duration::from_secs(5), async {
            loop {
                if let Some(found) = check() {
                    return found;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("condition not met in time")
    }

    #[test]
    fn stream_messages_parse_to_exact_decimals() {
        let bnb = id("BINANCE:BNBUSDT");
        let tick = StreamVenue::Binance
            .parse_quote(BINANCE_TICK, &bnb)
            .unwrap();
        assert_eq!(tick.bid.unwrap().as_decimal(), dec!(25.35190000));
        assert_eq!(tick.ask.unwrap().as_decimal(), dec!(25.36520000));
        assert_eq!(tick.last.as_decimal(), dec!(25.35855));
        assert_eq!(tick.size.as_decimal(), dec!(40.66000000));

        let btc = id("COINBASE:BTC-GBP");
        let tick = StreamVenue::Coinbase
            .parse_quote(COINBASE_TICK, &btc)
            .unwrap();
        assert_eq!(tick.last.as_decimal(), dec!(35461.82));
        assert_eq!(tick.bid.unwrap().as_decimal(), dec!(35443.79));
        assert_eq!(tick.ask.unwrap().as_decimal(), dec!(35461.82));
        assert_eq!(tick.size.as_decimal(), dec!(0.00001437));
    }

    #[test]
    fn control_messages_are_not_quotes_and_errors_are_reported() {
        let ack = StreamVenue::Binance.quote_symbol(r#"{"result":null,"id":1}"#);
        assert_eq!(ack.unwrap(), None);
        let beat = StreamVenue::Coinbase.quote_symbol(COINBASE_HEARTBEAT);
        assert_eq!(beat.unwrap(), None);
        let err = StreamVenue::Coinbase
            .quote_symbol(COINBASE_ERROR)
            .unwrap_err();
        assert!(err.to_string().contains("NOSUCH-USD"), "{err}");
        for bad in ["not json", "[]", r#"{"code":2,"msg":"Invalid request"}"#] {
            assert!(StreamVenue::Binance.quote_symbol(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn drops_quotes_on_disconnect_and_streams_again_after_reconnect() {
        let (listener, url) = server().await;
        // Two spellings of one Binance symbol share a subscription.
        let ids = [
            id("BINANCE:BNBUSDT"),
            id("BINANCE:BNB-USD"),
            id("KRAKEN:XBT"),
        ];
        let stream = QuoteStream::start_with(&ids, UNUSED, &url, UNUSED, FAST);

        let (mut ws, request) = accept(&listener).await;
        assert_eq!(request["method"], "SUBSCRIBE");
        assert_eq!(request["params"], json!(["bnbusdt@bookTicker"]));
        ws.send(Message::text(BINANCE_TICK)).await.unwrap();
        until(|| stream.latest(&ids[0])).await;
        assert_eq!(stream.latest(&ids[1]).unwrap().instrument, ids[1]);
        assert!(stream.latest(&ids[2]).is_none());

        drop(ws);
        until(|| stream.latest(&ids[0]).is_none().then_some(())).await;

        let (mut ws, _) = accept(&listener).await;
        assert!(stream.latest(&ids[0]).is_none());
        let newer = BINANCE_TICK.replace("25.3519", "25.3600");
        ws.send(Message::text(newer)).await.unwrap();
        let tick = until(|| stream.latest(&ids[0])).await;
        assert_eq!(tick.bid.unwrap().as_decimal(), dec!(25.36));
        assert!(stream.take_warnings().is_empty());
    }

    #[tokio::test]
    async fn malformed_messages_are_skipped_with_one_warning() {
        let (listener, url) = server().await;
        let bnb = id("BINANCE:BNBUSDT");
        let stream =
            QuoteStream::start_with(std::slice::from_ref(&bnb), UNUSED, &url, UNUSED, FAST);
        let (mut ws, _) = accept(&listener).await;
        let bad_price = BINANCE_TICK.replace("25.35190000", "abc");
        for bad in ["not json", bad_price.as_str()] {
            ws.send(Message::text(bad)).await.unwrap();
        }
        ws.send(Message::text(BINANCE_TICK)).await.unwrap();
        let tick = until(|| stream.latest(&bnb)).await;
        assert_eq!(tick.bid.unwrap().as_decimal(), dec!(25.3519));
        let warnings = stream.take_warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
    }

    #[tokio::test]
    async fn coinbase_subscription_snapshot_is_not_reported_as_live() {
        let (listener, url) = server().await;
        let btc = id("COINBASE:BTC-GBP");
        let stream =
            QuoteStream::start_with(std::slice::from_ref(&btc), UNUSED, UNUSED, &url, FAST);
        let (mut ws, request) = accept(&listener).await;
        assert_eq!(request["product_ids"], json!(["BTC-GBP"]));
        let live = COINBASE_TICK.replace(r#""price":"35461.82""#, r#""price":"35450.01""#);
        ws.send(Message::text(COINBASE_TICK)).await.unwrap();
        ws.send(Message::text(live)).await.unwrap();
        let tick = until(|| stream.latest(&btc)).await;
        assert_eq!(tick.last.as_decimal(), dec!(35450.01));
    }

    #[tokio::test]
    async fn unknown_prefix_never_opens_another_venues_stream() {
        let (listener, url) = server().await;
        let ids = ["KRAKEN:BTC-USD".parse().unwrap()];
        let stream = QuoteStream::start_with(&ids, &url, &url, &url, FAST);
        let connected = timeout(Duration::from_millis(200), listener.accept()).await;
        assert!(connected.is_err(), "opened a socket for an unknown prefix");
        assert!(stream.latest(&ids[0]).is_none());
    }

    #[tokio::test]
    async fn unreachable_or_closing_server_warns_once_and_never_answers() {
        let (listener, url) = server().await;
        let bnb = id("BINANCE:BNBUSDT");
        let stream =
            QuoteStream::start_with(std::slice::from_ref(&bnb), UNUSED, &url, UNUSED, FAST);
        // Several accept-then-close rounds, then a refused port.
        for _ in 0..3 {
            drop(accept(&listener).await);
        }
        drop(listener);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(stream.latest(&bnb).is_none());
        let warnings = stream.take_warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("polling instead"), "{warnings:?}");
    }

    #[tokio::test]
    async fn aged_quote_is_not_live() {
        let bnb = id("BINANCE:BNBUSDT");
        let stream = QuoteStream::start_with(&[], "", "", "", FAST);
        let tick = StreamVenue::Binance
            .parse_quote(BINANCE_TICK, &bnb)
            .unwrap();
        let now = Instant::now();
        lock(&stream.shared)
            .quotes
            .insert(bnb.clone(), (now, tick.clone()));
        assert!(stream.latest(&bnb).is_some());
        let aged = now.checked_sub(MAX_QUOTE_AGE).unwrap();
        lock(&stream.shared)
            .quotes
            .insert(bnb.clone(), (aged, tick));
        assert!(stream.latest(&bnb).is_none());
    }

    // Recorded from the live feed, pre-market.
    const YAHOO_AAPL: &str = r#"{"type":"pricing","message":"CgRBQVBMFeG6q0MY0JPv4dNoKgNOTVMwCDgARSIR2T5lAJm5P9gBBPUCAJm5P/0CIhHZPg=="}"#;
    // AAPL's message with the price replaced by 868527.12.
    const YAHOO_HUGE: &str = r#"{"type":"pricing","message":"CgRBQVBMFfIKVEkY0JPv4dNoKgNOTVMwCDgARSIR2T5lAJm5P9gBBPUCAJm5P/0CIhHZPg=="}"#;

    #[tokio::test]
    async fn shares_stream_in_one_batch_and_imprecise_prices_go_back_to_polling() {
        let (listener, url) = server().await;
        let ids = [id("NASDAQ:AAPL"), id("NSE:RELIANCE")];
        let stream = QuoteStream::start_with(&ids, &url, UNUSED, UNUSED, FAST);
        let (mut ws, request) = accept(&listener).await;
        assert_eq!(request, json!({"subscribe": ["AAPL", "RELIANCE.NS"]}));

        ws.send(Message::text(YAHOO_AAPL)).await.unwrap();
        let tick = until(|| stream.latest(&ids[0])).await;
        assert_eq!(tick.last.as_decimal(), dec!(343.46));
        // A recent trade keeps the polls fast, streamed or not; an old one lets them slow.
        assert!(!stream.may_rest(&ids[0], now_ts_ns()));
        assert!(stream.may_rest(&ids[0], 0));
        assert!(!stream.may_rest(&ids[1], now_ts_ns()));
        assert!(stream.may_rest(&ids[1], 0));

        ws.send(Message::text(YAHOO_HUGE)).await.unwrap();
        ws.send(Message::text(YAHOO_HUGE)).await.unwrap();
        until(|| stream.latest(&ids[0]).is_none().then_some(())).await;
        assert!(!stream.may_rest(&ids[0], 0));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let warnings = stream.take_warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");

        drop(ws);
        until(|| (!stream.may_rest(&ids[1], 0)).then_some(())).await;
    }
}
