//! One live feed: streamed ticks where a venue has a socket, polled quotes everywhere else.
//!
//! [`LiveFeed`] has two ways out, fed by the same ticks:
//!
//! - the event channel, in order, for a consumer that must see every tick;
//! - [`LiveFeed::state`] / [`LiveFeed::latest`], for a screen that only draws the newest one.
//!
//! The channel is bounded. When it is full the newest tick is left out of it and counted in
//! [`SymbolState::dropped`]; the state still shows that tick. A receiver that was dropped
//! costs nothing.
//!
//! ```no_run
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! use std::sync::Arc;
//! use stockwise_venues::{KeylessRouter, LiveConfig, LiveFeed};
//!
//! let ids = ["COINBASE:BTC-USD".parse()?, "AAPL".parse()?];
//! let router = Arc::new(KeylessRouter::new()?);
//! let (feed, mut events) = LiveFeed::start(&ids, router, LiveConfig::default());
//! while let Some(event) = events.recv().await {
//!     let id = event.instrument();
//!     println!("{id}: {:?} {:?}", feed.state(id).map(|s| s.status), event);
//! }
//! # Ok(())
//! # }
//! ```

use crate::feeds::route_venue;
use crate::feeds::stream::{
    BINANCE_WS_URL, COINBASE_WS_URL, QuoteStream, RECONNECT, Sink, StreamEvent, YAHOO_WS_URL,
};
use crate::traits::{MarketFeed, ReconnectPolicy, VenueError};
use rust_decimal::Decimal;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use stockwise_bus::{Kind, Notice, notice};
use stockwise_types::{InstrumentId, MarketEvent, Price, Qty, Tick};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

/// Shortest polling interval; anything lower is raised to it.
pub const MIN_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Shortest wait before a symbol with no answer is called stale.
const MIN_STALE_AFTER: Duration = Duration::from_secs(10);

/// Longest [`LiveFeed::settled`] waits for a first answer.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Polling interval while [`QuoteStream`] says a symbol may rest.
const QUIET_POLL: Duration = Duration::from_secs(15);

/// Settings for [`LiveFeed::start`].
#[derive(Debug, Clone)]
pub struct LiveConfig {
    /// How often a symbol is polled while it is not streaming.
    pub poll_interval: Duration,
    /// Per-symbol intervals that replace [`Self::poll_interval`].
    pub poll_overrides: BTreeMap<InstrumentId, Duration>,
    /// Event channel size.
    pub capacity: usize,
    /// Yahoo stream endpoint.
    pub yahoo_url: String,
    /// Binance stream endpoint.
    pub binance_url: String,
    /// Coinbase stream endpoint.
    pub coinbase_url: String,
    /// Socket backoff.
    pub reconnect: ReconnectPolicy,
}

impl Default for LiveConfig {
    fn default() -> Self {
        let url = |url: &str| {
            // For tests that start the program: a socket ignores the proxy settings that keep the other
            // requests on this computer. A release build has no such switch.
            #[cfg(debug_assertions)]
            if std::env::var_os("STOCKWISE_TEST_NO_STREAM").is_some() {
                return "ws://127.0.0.1:1".to_string();
            }
            url.to_string()
        };
        Self {
            poll_interval: Duration::from_secs(1),
            poll_overrides: BTreeMap::new(),
            capacity: 4096,
            yahoo_url: url(YAHOO_WS_URL),
            binance_url: url(BINANCE_WS_URL),
            coinbase_url: url(COINBASE_WS_URL),
            reconnect: RECONNECT,
        }
    }
}

/// Where a tick came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// A WebSocket message.
    Stream,
    /// A polled quote.
    Poll,
}

/// How a symbol is being fed right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolStatus {
    /// No answer yet.
    Connecting,
    /// A current quote is arriving on a socket.
    Streaming,
    /// Quotes are polled.
    Polling,
}

/// Snapshot of one symbol.
#[derive(Debug, Clone)]
pub struct SymbolState {
    /// The symbol.
    pub instrument: InstrumentId,
    /// Stream or poll.
    pub status: SymbolStatus,
    /// No answer for longer than three polling intervals (at least ten seconds).
    pub stale: bool,
    /// Why the last poll failed; cleared by the next tick.
    pub error: Option<Arc<VenueError>>,
    /// Newest tick, including unchanged repeats that were not put on the channel.
    pub latest: Option<Tick>,
    /// Streamed ticks put on the channel (or that would have been, with no receiver).
    pub streamed: u64,
    /// Polled ticks, counted the same way.
    pub polled: u64,
    /// Ticks left out because the channel was full.
    pub dropped: u64,
    /// Times the symbol went from answering to failing.
    pub outages: u64,
    /// Total time spent failing.
    pub outage: Duration,
    /// Why the socket is down, while it is; polls carry on meanwhile.
    pub stream_error: Option<String>,
    /// Times the socket went down or could not be opened. Failed retries are not counted again.
    pub stream_drops: u64,
    /// Total time the socket was down, so streamed ticks may be missing.
    pub stream_down: Duration,
}

/// Values that make a tick new. The time is kept only where it is the venue's own.
type Key = (Price, Qty, Option<Price>, Option<Price>, Option<i64>);

#[derive(Debug, Default)]
struct Entry {
    latest: Option<Tick>,
    sent: Option<(Key, Option<String>)>,
    answered_at: Option<Instant>,
    streamed_at: Option<Instant>,
    failing_since: Option<Instant>,
    /// Polls in a row that got no usable answer from the venue.
    unanswered: u32,
    error: Option<Arc<VenueError>>,
    streamed: u64,
    polled: u64,
    dropped: u64,
    outages: u64,
    outage: Duration,
    down_since: Option<Instant>,
    stream_error: Option<String>,
    stream_drops: u64,
    stream_down: Duration,
}

impl Entry {
    fn recovered(&mut self) {
        if let Some(since) = self.failing_since.take() {
            self.outage += since.elapsed();
        }
        self.error = None;
        self.unanswered = 0;
    }
}

/// Polls in a row that must fail before a symbol counts as without prices.
const LOST_AFTER: u32 = 2;
/// One symbol takes more, so that a feed that is down is told first and its symbols are not.
const SYMBOL_LOST_AFTER: u32 = 4;

/// The venues and symbols the user was last told are without prices. It outlives a feed, so that
/// one restarted during an outage still says when it is over.
static LOST: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

struct Hub {
    events: mpsc::Sender<MarketEvent>,
    stopped: AtomicBool,
    entries: Mutex<BTreeMap<InstrumentId, Entry>>,
    /// [`LOST`], except in tests. Locked after `entries`.
    lost: &'static Mutex<BTreeSet<String>>,
}

impl Hub {
    fn lock(&self) -> MutexGuard<'_, BTreeMap<InstrumentId, Entry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Tell the alert targets that a venue answers for none of its symbols here, or that it
    /// answers for others and not for `instrument`.
    fn tell_lost(&self, entries: &BTreeMap<InstrumentId, Entry>, instrument: &InstrumentId) {
        let venue = route_venue(instrument);
        let of_venue = || entries.iter().filter(|(id, _)| route_venue(id) == venue);
        let Some(this) = entries.get(instrument) else {
            return;
        };
        let (kind, subject, message) = if of_venue().all(|(_, e)| e.unanswered >= LOST_AFTER) {
            let more = match of_venue().count() - 1 {
                0 => String::new(),
                n => format!(" and {n} more"),
            };
            let message = format!("price feed {venue} lost: no answer for {instrument}{more}");
            (Kind::ConnectionLost, venue.to_string(), message)
        } else if this.unanswered >= SYMBOL_LOST_AFTER
            && of_venue().any(|(_, e)| e.answered_at > this.failing_since)
        {
            let message = format!("no prices for {instrument}: {venue} does not answer for it");
            (Kind::SymbolLost, instrument.to_string(), message)
        } else {
            // Not yet known whether it is this symbol or the whole feed.
            return;
        };
        let mut lost = self.lost.lock().unwrap_or_else(PoisonError::into_inner);
        if kind == Kind::SymbolLost && lost.contains(venue) {
            return;
        }
        if lost.insert(subject.clone()) {
            notice::send(Notice::new(kind, subject, message));
        }
    }

    /// Tell that what was lost answers again: any answer ends the outage of a venue. Returns
    /// whether it was the venue's.
    fn tell_back(&self, instrument: &InstrumentId) -> bool {
        let mut lost = self.lost.lock().unwrap_or_else(PoisonError::into_inner);
        if lost.is_empty() {
            return false;
        }
        let venue = route_venue(instrument);
        let venue_back = lost.remove(venue);
        if venue_back {
            let message = format!("price feed {venue} is back");
            notice::send(Notice::new(Kind::ConnectionBack, venue, message));
        }
        let symbol = instrument.to_string();
        if lost.remove(&symbol) {
            let message = format!("prices for {symbol} are back");
            notice::send(Notice::new(Kind::SymbolBack, symbol, message));
        }
        venue_back
    }

    fn on_stream(&self, event: StreamEvent) {
        match event {
            StreamEvent::Tick(tick, venue_time) => self.deliver(tick, venue_time, None),
            StreamEvent::Up(id) => self.socket(&id, None),
            StreamEvent::Down(id, error) => self.socket(&id, Some(error)),
        }
    }

    fn socket(&self, instrument: &InstrumentId, error: Option<String>) {
        let mut entries = self.lock();
        let Some(entry) = entries.get_mut(instrument) else {
            return;
        };
        if self.stopped.load(Ordering::Relaxed) {
            return;
        }
        if error.is_some() {
            if entry.down_since.is_none() {
                entry.down_since = Some(Instant::now());
                entry.stream_drops += 1;
            }
        } else if let Some(since) = entry.down_since.take() {
            entry.stream_down += since.elapsed();
        }
        entry.stream_error = error;
    }

    /// Record a tick and put it on the channel unless nothing changed. `polled_at` is when
    /// the poll that returned it began; `None` means it was streamed.
    fn deliver(&self, mut tick: Tick, venue_time: Option<String>, polled_at: Option<Instant>) {
        let mut entries = self.lock();
        if self.stopped.load(Ordering::Relaxed) {
            return;
        }
        if entries.contains_key(&tick.instrument) && self.tell_back(&tick.instrument) {
            // Its other symbols start afresh: polls made during the outage are still coming in.
            let venue = route_venue(&tick.instrument);
            for (_, e) in entries
                .iter_mut()
                .filter(|(id, _)| route_venue(id) == venue)
            {
                e.unanswered = 0;
            }
        }
        let Some(entry) = entries.get_mut(&tick.instrument) else {
            return;
        };
        let now = Instant::now();
        // Yahoo stamps quotes with market time, and its two sources disagree: outside regular
        // hours a poll returns the last close, and some streamed indices run minutes late.
        let market_time = route_venue(&tick.instrument) == "yahoo";
        let outdated = market_time && entry.latest.as_ref().is_some_and(|l| l.ts_ns > tick.ts_ns);
        // A polled Yahoo size is the day's volume, not a trade.
        if market_time && polled_at.is_some() {
            tick.size = Qty::new(Decimal::ZERO);
        }
        match polled_at {
            // A rejected message must not discard a poll already in flight.
            None if outdated => {}
            None => entry.streamed_at = Some(now),
            // A newer streamed quote arrived while this poll was in flight.
            Some(began) if entry.streamed_at.is_some_and(|at| at >= began) => return,
            Some(_) => {}
        }
        entry.answered_at = Some(now);
        entry.recovered();
        if outdated {
            return;
        }
        entry.latest = Some(tick.clone());

        // The crypto feeds stamp ticks on arrival, so their time does not make a tick new.
        let market_ts = market_time.then_some(tick.ts_ns);
        let key = (tick.last, tick.size, tick.bid, tick.ask, market_ts);
        if let Some((sent, sent_time)) = &mut entry.sent
            // Yahoo repeats a trade without its size when only the day's volume moved.
            && (*sent == key
                || market_time
                    && tick.size.as_decimal().is_zero()
                    && (sent.0, sent.4) == (key.0, key.4))
            && (venue_time.is_none() || sent_time.is_none() || *sent_time == venue_time)
        {
            if venue_time.is_some() {
                *sent_time = venue_time;
            }
            return;
        }
        match self.events.try_send(MarketEvent::Tick(tick)) {
            Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {
                entry.sent = Some((key, venue_time));
                if polled_at.is_some() {
                    entry.polled += 1;
                } else {
                    entry.streamed += 1;
                }
            }
            // Not marked as sent, so a later identical quote still gets through.
            Err(mpsc::error::TrySendError::Full(_)) => entry.dropped += 1,
        }
    }

    /// Whether the socket answers for `instrument`: it has a current quote, and for Yahoo one
    /// no older in market time than what is already known. Locks entries, then the stream.
    fn streaming(&self, stream: &QuoteStream, instrument: &InstrumentId) -> bool {
        let entries = self.lock();
        let newest = entries.get(instrument).and_then(|e| e.latest.as_ref());
        stream.latest(instrument).is_some_and(|quote| {
            route_venue(instrument) != "yahoo" || newest.is_none_or(|n| quote.ts_ns >= n.ts_ns)
        })
    }

    /// Whether polls of `instrument` can wait [`QUIET_POLL`]. A failing symbol never rests.
    fn resting(&self, stream: &QuoteStream, instrument: &InstrumentId) -> bool {
        self.lock().get(instrument).is_some_and(|entry| {
            let newest = entry.latest.as_ref();
            entry.error.is_none() && newest.is_some_and(|t| stream.may_rest(instrument, t.ts_ns))
        })
    }

    fn fail(&self, instrument: &InstrumentId, error: VenueError, began: Instant) {
        let mut entries = self.lock();
        let Some(entry) = entries.get_mut(instrument) else {
            return;
        };
        if self.stopped.load(Ordering::Relaxed) || entry.streamed_at.is_some_and(|at| at >= began) {
            return;
        }
        if entry.failing_since.is_none() {
            entry.failing_since = Some(Instant::now());
            entry.outages += 1;
        }
        // A 4xx answers the request, as for a symbol the venue does not take: the feed is there.
        // One that turns this computer away (429, 401 or 403) gives no prices for any symbol.
        let unanswered = match &error {
            VenueError::Disconnected(_)
            | VenueError::Timeout(_)
            | VenueError::RateLimited { .. } => true,
            VenueError::Rejected { reason, .. } => reason.ends_with("(auth rejected)"),
            VenueError::Http(detail) => !detail.contains(": HTTP 4"),
            _ => false,
        };
        if unanswered {
            entry.unanswered = entry.unanswered.saturating_add(1);
        } else {
            entry.unanswered = 0;
        }
        let lost = entry.unanswered >= LOST_AFTER;
        entry.error = Some(Arc::new(error));
        if lost {
            self.tell_lost(&entries, instrument);
        }
    }
}

async fn poll(
    hub: Arc<Hub>,
    stream: Arc<QuoteStream>,
    feed: Arc<dyn MarketFeed>,
    instrument: InstrumentId,
    interval: Duration,
) {
    let mut last_poll: Option<Instant> = None;
    loop {
        let mut wait = interval;
        // The one place that decides between stream and poll: the stream answers only while
        // its socket is open and its quote is current. A resting symbol still wakes every
        // interval, so a dropped socket is polled at once.
        if !hub.streaming(&stream, &instrument)
            && (last_poll.is_none_or(|at| at.elapsed() >= QUIET_POLL)
                || !hub.resting(&stream, &instrument))
        {
            let began = Instant::now();
            last_poll = Some(began);
            match feed.fetch_quote(&instrument).await {
                Ok(tick) => hub.deliver(tick, None, Some(began)),
                Err(err) => {
                    if let VenueError::RateLimited { retry_after_ms, .. } = &err {
                        let asked = retry_after_ms.map_or(MIN_STALE_AFTER, Duration::from_millis);
                        wait = wait.max(asked);
                    }
                    hub.fail(&instrument, err, began);
                }
            }
        }
        tokio::time::sleep(wait).await;
    }
}

/// A running feed. Dropping it stops the polls, closes the sockets and ends the channel.
pub struct LiveFeed {
    hub: Arc<Hub>,
    stream: Arc<QuoteStream>,
    instruments: Vec<(InstrumentId, Duration)>,
    _polls: JoinSet<()>,
}

impl LiveFeed {
    /// Start feeding `instruments`, polling `feed` for those that are not streaming.
    /// Returns at once. Must be called inside a Tokio runtime.
    #[must_use]
    pub fn start(
        instruments: &[InstrumentId],
        feed: Arc<dyn MarketFeed>,
        config: LiveConfig,
    ) -> (Self, mpsc::Receiver<MarketEvent>) {
        let (events, receiver) = mpsc::channel(config.capacity.max(1));
        let mut unique: Vec<(InstrumentId, Duration)> = Vec::new();
        for id in instruments {
            if unique.iter().all(|(known, _)| known != id) {
                let interval = config.poll_overrides.get(id).copied();
                let interval = interval.unwrap_or(config.poll_interval);
                unique.push((id.clone(), interval.max(MIN_POLL_INTERVAL)));
            }
        }
        let hub = Arc::new(Hub {
            events,
            stopped: AtomicBool::new(false),
            lost: &LOST,
            entries: Mutex::new(
                unique
                    .iter()
                    .map(|(id, _)| (id.clone(), Entry::default()))
                    .collect(),
            ),
        });
        let sink: Sink = {
            let hub = Arc::clone(&hub);
            Arc::new(move |event| hub.on_stream(event))
        };
        let ids: Vec<InstrumentId> = unique.iter().map(|(id, _)| id.clone()).collect();
        let stream = Arc::new(QuoteStream::start_sinking(
            &ids,
            [&config.yahoo_url, &config.binance_url, &config.coinbase_url],
            config.reconnect,
            Some(sink),
        ));
        let mut polls = JoinSet::new();
        for (id, interval) in &unique {
            polls.spawn(poll(
                Arc::clone(&hub),
                Arc::clone(&stream),
                Arc::clone(&feed),
                id.clone(),
                *interval,
            ));
        }
        (
            Self {
                hub,
                stream,
                instruments: unique,
                _polls: polls,
            },
            receiver,
        )
    }

    /// Current state of one symbol, or `None` if the feed was not started with it.
    #[must_use]
    pub fn state(&self, instrument: &InstrumentId) -> Option<SymbolState> {
        let interval = self.instruments.iter().find(|(id, _)| id == instrument)?.1;
        let streaming = self.hub.streaming(&self.stream, instrument);
        let entries = self.hub.lock();
        let entry = entries.get(instrument)?;
        let resting = entry
            .latest
            .as_ref()
            .is_some_and(|t| self.stream.may_rest(instrument, t.ts_ns));
        let interval = if resting {
            interval.max(QUIET_POLL)
        } else {
            interval
        };
        let stale_after = (interval * 3).max(MIN_STALE_AFTER);
        Some(SymbolState {
            instrument: instrument.clone(),
            status: match entry.latest {
                _ if streaming => SymbolStatus::Streaming,
                None if entry.error.is_none() => SymbolStatus::Connecting,
                _ => SymbolStatus::Polling,
            },
            stale: entry
                .answered_at
                .is_some_and(|at| at.elapsed() > stale_after),
            error: entry.error.clone(),
            latest: entry.latest.clone(),
            streamed: entry.streamed,
            polled: entry.polled,
            dropped: entry.dropped,
            stream_error: entry.stream_error.clone(),
            stream_drops: entry.stream_drops,
            stream_down: entry.stream_down
                + entry.down_since.map_or(Duration::ZERO, |at| at.elapsed()),
            outages: entry.outages,
            outage: entry.outage
                + entry
                    .failing_since
                    .map_or(Duration::ZERO, |at| at.elapsed()),
        })
    }

    /// Every symbol's state, in the order given to [`LiveFeed::start`].
    #[must_use]
    pub fn states(&self) -> Vec<SymbolState> {
        self.instruments
            .iter()
            .filter_map(|(id, _)| self.state(id))
            .collect()
    }

    /// Newest tick of one symbol.
    #[must_use]
    pub fn latest(&self, instrument: &InstrumentId) -> Option<Tick> {
        self.hub.lock().get(instrument)?.latest.clone()
    }

    /// Wait until every symbol has a tick or an error.
    pub async fn settled(&self) {
        let began = Instant::now();
        while began.elapsed() < SETTLE_TIMEOUT
            && self
                .hub
                .lock()
                .values()
                .any(|e| e.latest.is_none() && e.error.is_none())
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Put nothing more on the channel and freeze the counts, so that what is still queued
    /// matches them.
    pub fn stop(&self) {
        // Under the lock, so no delivery is half done when this returns.
        let _entries = self.hub.lock();
        self.hub.stopped.store(true, Ordering::Relaxed);
    }

    /// Stream warnings raised since the last call.
    #[must_use]
    pub fn take_warnings(&self) -> Vec<String> {
        self.stream.take_warnings()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::now_ts_ns;
    use async_trait::async_trait;
    use futures_util::{SinkExt, StreamExt};
    use rust_decimal_macros::dec;
    use std::sync::atomic::AtomicU32;
    use stockwise_types::{Bar, SessionState};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::{WebSocketStream, accept_async};

    const PRODUCT: &str = "BTC-USD";
    /// Refuses connections, so no test reaches the real Yahoo.
    const NO_YAHOO: &str = "ws://127.0.0.1:1";

    /// Polled feed whose price is whatever the test last set; `0` makes it fail.
    #[derive(Default)]
    struct Fake {
        price: AtomicU32,
        calls: AtomicU32,
        /// Added to the call number to make the market time.
        base_ns: i64,
    }

    #[async_trait]
    impl MarketFeed for Fake {
        fn id(&self) -> &str {
            "fake"
        }

        async fn fetch_quote(&self, instrument: &InstrumentId) -> Result<Tick, VenueError> {
            let calls = self.calls.fetch_add(1, Ordering::SeqCst);
            match self.price.load(Ordering::SeqCst) {
                0 => Err(VenueError::Http("down".to_string())),
                price => Ok(tick(instrument, price, self.base_ns + i64::from(calls) + 1)),
            }
        }

        async fn fetch_bars(
            &self,
            _: &InstrumentId,
            _: &str,
            _: usize,
        ) -> Result<Vec<Bar>, VenueError> {
            Ok(Vec::new())
        }
    }

    fn tick(instrument: &InstrumentId, price: u32, ts_ns: i64) -> Tick {
        let price = Price::from_mantissa(i64::from(price), 0).unwrap();
        Tick {
            instrument: instrument.clone(),
            ts_ns,
            last: price,
            size: Qty::new(Decimal::ONE),
            bid: Some(price),
            ask: Some(price),
            session: SessionState::Regular,
        }
    }

    fn fake(price: u32) -> Arc<Fake> {
        let fake = Fake::default();
        fake.price.store(price, Ordering::SeqCst);
        Arc::new(fake)
    }

    fn message(price: u32, second: u32) -> Message {
        Message::text(format!(
            r#"{{"type":"ticker","product_id":"{PRODUCT}","price":"{price}","best_bid":"{price}","best_ask":"{price}","last_size":"1","time":"2026-12-22T12:00:{second:02}Z"}}"#
        ))
    }

    async fn server() -> (TcpListener, LiveConfig) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = LiveConfig {
            poll_interval: Duration::ZERO,
            yahoo_url: NO_YAHOO.to_string(),
            coinbase_url: format!("ws://{}", listener.local_addr().unwrap()),
            reconnect: ReconnectPolicy::new(10, 40, None),
            ..LiveConfig::default()
        };
        (listener, config)
    }

    /// Accept one client, read its subscription and send the snapshot the worker skips.
    async fn accept(listener: &TcpListener) -> WebSocketStream<TcpStream> {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(tcp).await.unwrap();
        ws.next().await.unwrap().unwrap();
        ws.send(message(1, 0)).await.unwrap();
        ws
    }

    async fn next(events: &mut mpsc::Receiver<MarketEvent>) -> Tick {
        match tokio::time::timeout(Duration::from_secs(5), events.recv()).await {
            Ok(Some(MarketEvent::Tick(tick))) => tick,
            other => panic!("expected a tick, got {other:?}"),
        }
    }

    async fn until(mut check: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !check() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("condition not met in time");
    }

    fn btc() -> InstrumentId {
        "COINBASE:BTC-USD".parse().unwrap()
    }

    #[tokio::test]
    async fn streams_in_order_then_polls_through_a_drop_and_returns() {
        let (listener, config) = server().await;
        let polled = fake(50);
        let (feed, mut events) = LiveFeed::start(&[btc()], polled.clone(), config);
        assert_eq!(next(&mut events).await.last.as_decimal(), dec!(50));

        let mut ws = accept(&listener).await;
        for (price, second) in [(101, 1), (102, 2), (102, 2), (102, 3), (103, 4)] {
            ws.send(message(price, second)).await.unwrap();
        }
        // The repeat at second 2 is left out; the same price at a new time is kept.
        for price in [101, 102, 102, 103] {
            assert_eq!(
                next(&mut events).await.last.as_decimal(),
                Decimal::from(price)
            );
        }
        let state = feed.state(&btc()).unwrap();
        assert_eq!(state.status, SymbolStatus::Streaming);
        assert_eq!((state.streamed, state.polled), (4, 1));

        polled.price.store(60, Ordering::SeqCst);
        drop(ws);
        assert_eq!(next(&mut events).await.last.as_decimal(), dec!(60));
        let state = feed.state(&btc()).unwrap();
        assert_eq!(state.status, SymbolStatus::Polling);
        assert_eq!(state.stream_drops, 1);
        assert!(state.stream_error.is_some() && state.error.is_none());

        let mut ws = accept(&listener).await;
        ws.send(message(104, 5)).await.unwrap();
        assert_eq!(next(&mut events).await.last.as_decimal(), dec!(104));
        let state = feed.state(&btc()).unwrap();
        assert_eq!(state.status, SymbolStatus::Streaming);
        assert_eq!((state.stream_drops, state.stream_error), (1, None));
        assert!(state.stream_down > Duration::ZERO);

        feed.stop();
        ws.send(message(105, 6)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(events.try_recv().is_err(), "tick sent after stop");

        drop(feed);
        until(|| events.try_recv() == Err(mpsc::error::TryRecvError::Disconnected)).await;
    }

    #[tokio::test]
    async fn unchanged_polls_are_sent_once_and_failures_are_counted() {
        let polled = fake(7);
        let id: InstrumentId = "BINANCE:BNBUSDT".parse().unwrap();
        let config = LiveConfig {
            poll_interval: Duration::ZERO,
            binance_url: "ws://127.0.0.1:1".to_string(),
            ..LiveConfig::default()
        };
        let (feed, mut events) = LiveFeed::start(std::slice::from_ref(&id), polled.clone(), config);
        until(|| polled.calls.load(Ordering::SeqCst) >= 3).await;
        next(&mut events).await;
        assert!(events.try_recv().is_err(), "repeat quote sent twice");
        // Repeats still move the shown timestamp.
        assert!(feed.latest(&id).unwrap().ts_ns > 1);

        polled.price.store(0, Ordering::SeqCst);
        until(|| feed.state(&id).unwrap().error.is_some()).await;
        polled.price.store(8, Ordering::SeqCst);
        next(&mut events).await;
        let state = feed.state(&id).unwrap();
        assert!(state.error.is_none());
        assert_eq!(state.outages, 1);
        assert!(state.outage > Duration::ZERO);
    }

    #[tokio::test]
    async fn full_channel_drops_the_newest_and_redelivers_it_later() {
        let polled = fake(1);
        let id: InstrumentId = "AAPL".parse().unwrap();
        let config = LiveConfig {
            yahoo_url: NO_YAHOO.to_string(),
            capacity: 1,
            poll_interval: Duration::ZERO,
            ..LiveConfig::default()
        };
        let (feed, mut events) = LiveFeed::start(std::slice::from_ref(&id), polled.clone(), config);
        // Yahoo-routed ticks carry market time, so every poll here is new.
        until(|| feed.state(&id).unwrap().dropped >= 2).await;
        assert_eq!(events.len(), 1);
        assert!(feed.latest(&id).unwrap().ts_ns >= 3);
        assert_eq!(next(&mut events).await.ts_ns, 1);
        assert!(next(&mut events).await.ts_ns > 1);
    }

    #[tokio::test]
    async fn state_keeps_updating_without_a_receiver() {
        let polled = fake(1);
        let id: InstrumentId = "AAPL".parse().unwrap();
        let config = LiveConfig {
            yahoo_url: NO_YAHOO.to_string(),
            ..LiveConfig::default()
        };
        let (feed, events) = LiveFeed::start(std::slice::from_ref(&id), polled, config);
        drop(events);
        feed.settled().await;
        until(|| feed.latest(&id).unwrap().ts_ns > 1).await;
        assert_eq!(feed.state(&id).unwrap().dropped, 0);
    }

    // Recorded from the live feed: AAPL 343.46, dated 1_797_949_089 s.
    const YAHOO_AAPL: &str = r#"{"type":"pricing","message":"CgRBQVBMFeG6q0MY0JPv4dNoKgNOTVMwCDgARSIR2T5lAJm5P9gBBPUCAJm5P/0CIhHZPg=="}"#;

    #[tokio::test]
    async fn a_streamed_share_is_not_polled_again_or_overwritten_by_an_older_close() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = LiveConfig {
            poll_interval: Duration::ZERO,
            yahoo_url: format!("ws://{}", listener.local_addr().unwrap()),
            reconnect: ReconnectPolicy::new(10_000, 10_000, None),
            ..LiveConfig::default()
        };
        // Polls carry ancient market times, like a last close before the open.
        let polled = fake(342);
        let id: InstrumentId = "AAPL".parse().unwrap();
        let (feed, mut events) = LiveFeed::start(std::slice::from_ref(&id), polled.clone(), config);
        assert_eq!(next(&mut events).await.last.as_decimal(), dec!(342));
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(tcp).await.unwrap();
        ws.next().await.unwrap().unwrap();

        ws.send(Message::text(YAHOO_AAPL)).await.unwrap();
        assert_eq!(next(&mut events).await.last.as_decimal(), dec!(343.46));
        let calls = polled.calls.load(Ordering::SeqCst);
        tokio::time::sleep(MIN_POLL_INTERVAL * 3).await;
        assert_eq!(
            polled.calls.load(Ordering::SeqCst),
            calls,
            "quiet share polled"
        );
        assert_eq!(feed.state(&id).unwrap().status, SymbolStatus::Streaming);

        // The socket drops: polling is back within an interval, and the old close it returns
        // does not replace the newer streamed price.
        drop(ws);
        until(|| polled.calls.load(Ordering::SeqCst) >= calls + 2).await;
        assert_eq!(feed.latest(&id).unwrap().last.as_decimal(), dec!(343.46));
        assert!(events.try_recv().is_err());
        assert_eq!(feed.state(&id).unwrap().status, SymbolStatus::Polling);
    }

    // The recorded AAPL message (343.46), renamed to the index.
    const YAHOO_GSPC_OLD: &str = r#"{"type":"pricing","message":"CgVeR1NQQxXhuqtDGNCT7+HTaCoDTk1TMAg4AEUiEdk+ZQCZuT/YAQT1AgCZuT/9AiIR2T4="}"#;

    #[tokio::test]
    async fn a_stream_quote_older_than_the_poll_does_not_stop_polling() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = LiveConfig {
            poll_interval: Duration::ZERO,
            yahoo_url: format!("ws://{}", listener.local_addr().unwrap()),
            ..LiveConfig::default()
        };
        // Polls are newer than the streamed message, as when an index stream lags.
        let polled = Arc::new(Fake {
            price: AtomicU32::new(342),
            base_ns: now_ts_ns(),
            ..Fake::default()
        });
        let ahead: InstrumentId = "^GSPC".parse().unwrap();
        let (feed, mut events) =
            LiveFeed::start(std::slice::from_ref(&ahead), polled.clone(), config);
        let first = next(&mut events).await;
        assert_eq!(first.size.as_decimal(), Decimal::ZERO, "day volume as size");
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(tcp).await.unwrap();
        ws.next().await.unwrap().unwrap();
        ws.send(Message::text(YAHOO_GSPC_OLD)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let calls = polled.calls.load(Ordering::SeqCst);
        until(|| polled.calls.load(Ordering::SeqCst) >= calls + 2).await;
        let state = feed.state(&ahead).unwrap();
        assert_eq!((state.status, state.streamed), (SymbolStatus::Polling, 0));
        assert_eq!(state.latest.unwrap().last.as_decimal(), dec!(342));
    }

    #[tokio::test]
    async fn a_symbol_the_stream_never_sends_is_still_answered_by_polling() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = LiveConfig {
            poll_interval: Duration::ZERO,
            yahoo_url: format!("ws://{}", listener.local_addr().unwrap()),
            ..LiveConfig::default()
        };
        let polled = fake(0);
        let id: InstrumentId = "NOSUCH".parse().unwrap();
        let (feed, _events) = LiveFeed::start(std::slice::from_ref(&id), polled.clone(), config);
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(tcp).await.unwrap();
        ws.next().await.unwrap().unwrap();
        until(|| feed.state(&id).unwrap().error.is_some()).await;
        let calls = polled.calls.load(Ordering::SeqCst);
        until(|| polled.calls.load(Ordering::SeqCst) >= calls + 2).await;
    }

    #[test]
    fn only_a_venue_that_answers_for_nothing_is_lost_and_a_new_feed_says_it_is_back() {
        thread_local!(static TOLD: std::cell::RefCell<Vec<(Kind, String)>> = Default::default());
        notice::listen(Box::new(|n| {
            TOLD.with_borrow_mut(|t| t.push((n.kind, n.subject)));
        }));
        static SAID: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
        let ids: [InstrumentId; 3] = ["AAPL", "MSFT", "TSLA"].map(|s| s.parse().unwrap());
        let [aapl, msft, tsla] = &ids;
        let start = || Hub {
            events: mpsc::channel(8).0,
            stopped: AtomicBool::new(false),
            entries: Mutex::new(ids.clone().map(|id| (id, Entry::default())).into()),
            lost: &SAID,
        };
        let fail = |hub: &Hub, id| {
            hub.fail(id, VenueError::Timeout("down".into()), Instant::now());
        };
        let answer = |hub: &Hub, id| hub.deliver(tick(id, 1, 1), None, Some(Instant::now()));

        // One symbol fails while another answers.
        let hub = start();
        fail(&hub, aapl);
        answer(&hub, msft);
        fail(&hub, aapl);
        fail(&hub, aapl);
        assert_eq!(TOLD.take(), []);
        fail(&hub, aapl);
        fail(&hub, aapl);
        assert_eq!(TOLD.take(), [(Kind::SymbolLost, aapl.to_string())]);
        answer(&hub, aapl);
        assert_eq!(TOLD.take(), [(Kind::SymbolBack, aapl.to_string())]);

        // An outage, with one answer still arriving as it starts: one message, about the feed.
        let hub = start();
        ids.iter().for_each(|id| answer(&hub, id));
        fail(&hub, aapl);
        answer(&hub, msft);
        for _ in 0..5 {
            ids.iter().for_each(|id| fail(&hub, id));
        }
        assert_eq!(TOLD.take(), [(Kind::ConnectionLost, "yahoo".to_string())]);

        // It ends, with polls made during it still failing: one message again.
        answer(&hub, msft);
        fail(&hub, aapl);
        fail(&hub, tsla);
        answer(&hub, aapl);
        answer(&hub, tsla);
        assert_eq!(TOLD.take(), [(Kind::ConnectionBack, "yahoo".to_string())]);

        // Restarted while lost: the new feed still says it is back.
        for _ in 0..2 {
            ids.iter().for_each(|id| fail(&hub, id));
        }
        let hub = start();
        answer(&hub, msft);
        let kinds: Vec<Kind> = TOLD.take().into_iter().map(|(kind, _)| kind).collect();
        assert_eq!(kinds, [Kind::ConnectionLost, Kind::ConnectionBack]);

        // A symbol the venue turns down is not a lost feed.
        for _ in 0..3 {
            let refused = VenueError::Http("yahoo: HTTP 400 no such symbol".into());
            hub.fail(aapl, refused, Instant::now());
        }
        assert_eq!(TOLD.take(), []);

        // Nor is one that answers between two failures.
        let hub = start();
        for id in &ids {
            fail(&hub, id);
            let refused = VenueError::Http("yahoo: HTTP 400 no such symbol".into());
            hub.fail(id, refused, Instant::now());
            fail(&hub, id);
        }
        assert_eq!(TOLD.take(), []);

        // One that turns this computer away is.
        let limited = || VenueError::RateLimited {
            venue: "yahoo".into(),
            retry_after_ms: None,
        };
        let blocked = || VenueError::Rejected {
            venue: "yahoo".into(),
            reason: "HTTP 403 (auth rejected)".into(),
        };
        for turned_away in [&limited as &dyn Fn() -> VenueError, &blocked] {
            let hub = start();
            for _ in 0..2 {
                for id in &ids {
                    hub.fail(id, turned_away(), Instant::now());
                }
            }
            answer(&hub, msft);
            let kinds: Vec<Kind> = TOLD.take().into_iter().map(|(kind, _)| kind).collect();
            assert_eq!(kinds, [Kind::ConnectionLost, Kind::ConnectionBack]);
        }
    }
}
