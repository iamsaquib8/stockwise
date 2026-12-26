//! Live resources an AI app can subscribe to: quotes, an order book, running strategies and the
//! risk limits.
//!
//! One [`Hub`] serves every connection. While at least one subscription exists, a single task feeds
//! it and publishes what changed on a [`LiveBus`]; with none left the task ends, and its sockets and
//! polls with it. A subscriber is only told that a resource changed, at most once per
//! [`StreamSettings::min_gap`], and reads the newest state when it wants to.

use crate::quote;
use crate::runs;
use crate::server::{DISCLAIMER, McpContext, book_to_json, tick_to_json};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use stockwise_bus::{BusEvent, EventEnvelope, LiveBus};
use stockwise_types::{InstrumentId, MarketEvent, OrderBookL2, RiskLimits};
use stockwise_venues::{
    KeylessRouter, Listing, LiveConfig, LiveFeed, MarketFeed, SymbolState, SymbolStatus,
    VenueError, ensure_supported, route_venue,
};
use tokio::sync::broadcast::error::{RecvError, TryRecvError};
use tokio::sync::{Notify, broadcast, mpsc};
use tokio::task::{JoinHandle, JoinSet};

pub(crate) const RISK_URI: &str = "stockwise://risk/state";
pub(crate) const RUNS_URI: &str = "stockwise://engine/runs";
pub(crate) const QUOTES_URI: &str = "stockwise://streams/quotes";
pub(crate) const BOOK_URI: &str = "stockwise://streams/orderbook/";

const OFFLINE: &str = "live quotes are not enabled (offline mode)";

/// For the whole server, whatever the number of connections.
const MAX_SUBSCRIPTIONS: usize = 32;
const MAX_QUOTED: usize = 50;
const MAX_BOOKS: usize = 5;
/// In one quotes resource.
const MAX_SYMBOLS: usize = 25;
const BOOK_DEPTH: usize = 10;

/// How often the limits, the running strategies and late feeds are looked at.
const CHECK_EVERY: Duration = Duration::from_secs(1);
/// A price older than this in an open market is called late.
const LATE_SECS: i64 = 120;
/// Fewer unread updates never end a subscription, so one to the rarely changing limits stays.
const MANY_UNREAD: u32 = 60;
const LISTING_TTL: Duration = Duration::from_secs(600);
const LISTING_RETRY: Duration = Duration::from_secs(60);

/// How the live resources are fed.
#[derive(Debug, Clone)]
pub struct StreamSettings {
    /// Symbols of `stockwise://streams/quotes` when the app names none.
    pub watch: Vec<InstrumentId>,
    /// Sockets and polling.
    pub live: LiveConfig,
    /// Shortest time between two updates of one resource to one app.
    pub min_gap: Duration,
    /// How long changes of what is followed are gathered before the feeds are started again, so that
    /// an app that comes and goes cannot cause a request for every symbol each time.
    pub gather: Duration,
    /// How often an order book is fetched.
    pub book_poll: Duration,
    /// A subscription ends when many updates in a row have not been read for this long. An app that
    /// went away over HTTP cannot be told from a quiet one in any other way.
    pub unread: Duration,
    /// An HTTP session ends after this long without traffic. Apps that follow a resource are asked for
    /// a sign of life before that.
    pub idle: Duration,
}

impl Default for StreamSettings {
    fn default() -> Self {
        Self {
            watch: Vec::new(),
            live: LiveConfig {
                poll_interval: Duration::from_secs(2),
                ..LiveConfig::default()
            },
            min_gap: Duration::from_secs(1),
            gather: Duration::from_secs(1),
            book_poll: Duration::from_secs(2),
            unread: Duration::from_secs(600),
            idle: Duration::from_secs(300),
        }
    }
}

/// What a live resource shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Topic {
    Quotes(Vec<InstrumentId>),
    Book(InstrumentId),
    Runs,
    Risk,
}

const RUNS_CHANGED: &str = "runs";
const RISK_CHANGED: &str = "risk";

fn quote_key(id: &InstrumentId) -> String {
    format!("quote {id}")
}

fn book_key(id: &InstrumentId) -> String {
    format!("book {id}")
}

impl Topic {
    fn wants(&self, event: &BusEvent) -> bool {
        match (self, event) {
            (Self::Quotes(ids), BusEvent::Market(MarketEvent::Tick(t))) => {
                ids.contains(&t.instrument)
            }
            (Self::Quotes(ids), BusEvent::Changed { what }) => {
                ids.iter().any(|id| quote_key(id) == *what)
            }
            (Self::Book(id), BusEvent::Market(MarketEvent::BookSnapshot(b))) => b.instrument == *id,
            (Self::Book(id), BusEvent::Changed { what }) => book_key(id) == *what,
            (Self::Runs, BusEvent::Changed { what }) => what == RUNS_CHANGED,
            (Self::Risk, BusEvent::Changed { what }) => what == RISK_CHANGED,
            (Self::Risk, BusEvent::KillSwitch { .. }) => true,
            _ => false,
        }
    }
}

/// `%5E` and the like. A broken escape is kept as it is and then fails as a symbol.
fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let code = (bytes[i] == b'%')
            .then(|| text.get(i + 1..i + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        out.push(code.unwrap_or(bytes[i]));
        i += if code.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn symbol(raw: &str) -> Result<InstrumentId, String> {
    let id: InstrumentId = raw
        .parse()
        .map_err(|e| format!("invalid instrument `{raw}`: {e}"))?;
    ensure_supported(&id).map_err(|e| e.to_string())?;
    Ok(id)
}

/// Which live resource `uri` names; `None` when it is not one of them.
pub(crate) fn parse(uri: &str, watch: &[InstrumentId]) -> Option<Result<Topic, String>> {
    match uri {
        RISK_URI => return Some(Ok(Topic::Risk)),
        RUNS_URI => return Some(Ok(Topic::Runs)),
        _ => {}
    }
    if let Some(raw) = uri.strip_prefix(BOOK_URI) {
        return Some(symbol(&decode(raw)).map(Topic::Book));
    }
    let rest = uri.strip_prefix(QUOTES_URI)?;
    let listed = match rest.strip_prefix("?symbols=") {
        Some(list) => decode(list),
        None if rest.is_empty() => {
            let mut ids = watch.to_vec();
            ids.truncate(MAX_SYMBOLS);
            return Some(if ids.is_empty() {
                Err(format!(
                    "no symbols: use {QUOTES_URI}?symbols=AAPL,INFY.NS or add a watch list to the settings"
                ))
            } else {
                Ok(Topic::Quotes(ids))
            });
        }
        None => return None,
    };
    let mut ids: Vec<InstrumentId> = Vec::new();
    for raw in listed.split(',').filter(|s| !s.trim().is_empty()) {
        match symbol(raw) {
            Ok(id) if ids.contains(&id) => {}
            Ok(id) => ids.push(id),
            Err(e) => return Some(Err(e)),
        }
    }
    Some(match ids.len() {
        0 => Err("no symbols after `symbols=`".into()),
        1..=MAX_SYMBOLS => Ok(Topic::Quotes(ids)),
        n => Err(format!(
            "{n} symbols in one resource; at most {MAX_SYMBOLS} are allowed"
        )),
    })
}

/// Only Binance and Coinbase show their order book without a login.
fn no_book(id: &InstrumentId) -> Option<String> {
    (route_venue(id) == "yahoo").then(|| {
        format!(
            "there is no order book for {id}: its free price feed (Yahoo Finance) has none. Only coins on Binance and Coinbase have one here"
        )
    })
}

#[derive(Default)]
struct Book {
    latest: Option<OrderBookL2>,
    answered_at: Option<Instant>,
    error: Option<String>,
    /// The apps were told that it is late.
    told_late: bool,
}

impl Book {
    /// When the venue last answered, if that is too long ago or it failed since.
    fn late(&self, poll: Duration) -> Option<Instant> {
        self.answered_at
            .filter(|at| self.error.is_some() || at.elapsed() > poll * 3)
    }
}

#[derive(Default)]
struct State {
    next: u64,
    subscribed: BTreeMap<u64, Topic>,
    /// The task that feeds the subscriptions is running.
    driving: bool,
    quotes: BTreeMap<InstrumentId, SymbolState>,
    books: BTreeMap<InstrumentId, Book>,
    listings: BTreeMap<InstrumentId, (Instant, Listing)>,
    /// Symbols whose last trade is older than [`LATE_SECS`].
    aged: BTreeSet<InstrumentId>,
}

impl State {
    fn quoted(&self) -> BTreeSet<InstrumentId> {
        let topics = self.subscribed.values();
        let ids = topics.filter_map(|t| match t {
            Topic::Quotes(ids) => Some(ids.iter().cloned()),
            _ => None,
        });
        ids.flatten().collect()
    }

    fn booked(&self) -> BTreeSet<InstrumentId> {
        let topics = self.subscribed.values();
        topics
            .filter_map(|t| match t {
                Topic::Book(id) => Some(id.clone()),
                _ => None,
            })
            .collect()
    }

    fn follows(&self, topic: &Topic) -> bool {
        self.subscribed.values().any(|t| t == topic)
    }
}

/// The live resources of one server.
pub(crate) struct Hub {
    ctx: Arc<McpContext>,
    pub(crate) settings: StreamSettings,
    bus: LiveBus,
    /// The set of subscriptions changed.
    changed: Notify,
    state: Mutex<State>,
}

/// One subscription. Dropping it ends it.
pub(crate) struct Subscription {
    hub: Arc<Hub>,
    id: u64,
    topic: Topic,
    events: broadcast::Receiver<EventEnvelope<BusEvent>>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.hub.lock().subscribed.remove(&self.id);
        self.hub.changed.notify_one();
    }
}

/// When each resource was last read over one connection.
pub(crate) type Reads = Arc<Mutex<HashMap<String, Instant>>>;

impl Subscription {
    /// Call `send` for the changes of this topic until it returns `false`.
    ///
    /// `reads` and the URI end it when the updates are not read any more.
    pub(crate) async fn forward<F: Future<Output = bool>>(
        mut self,
        reads: Option<(Reads, String)>,
        send: impl Fn() -> F,
    ) {
        let gap = self.hub.settings.min_gap;
        let mut unread = (Instant::now(), 0);
        loop {
            // A receiver that fell behind missed something, which may have been its own topic.
            match self.events.recv().await {
                Ok(event) if !self.topic.wants(&event.payload) => continue,
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => return,
            }
            loop {
                if let Some((reads, uri)) = &reads {
                    let read = reads.lock().unwrap_or_else(PoisonError::into_inner);
                    if unread.1 == 0 || read.get(uri).is_some_and(|at| *at >= unread.0) {
                        unread = (Instant::now(), 0);
                    }
                    unread.1 += 1;
                    if unread.1 > MANY_UNREAD && unread.0.elapsed() > self.hub.settings.unread {
                        return;
                    }
                }
                if !send().await {
                    return;
                }
                tokio::time::sleep(gap).await;
                if !self.missed_one() {
                    break;
                }
            }
        }
    }

    /// Empty the queue. Whether anything in it was about this topic.
    fn missed_one(&mut self) -> bool {
        let mut missed = false;
        loop {
            match self.events.try_recv() {
                Ok(event) => missed |= self.topic.wants(&event.payload),
                Err(TryRecvError::Lagged(_)) => missed = true,
                Err(TryRecvError::Empty | TryRecvError::Closed) => return missed,
            }
        }
    }
}

struct Task(JoinHandle<()>);

impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Feed {
    ids: BTreeSet<InstrumentId>,
    live: LiveFeed,
    events: mpsc::Receiver<MarketEvent>,
}

impl Hub {
    pub(crate) fn new(ctx: Arc<McpContext>, settings: StreamSettings) -> Self {
        Self {
            ctx,
            settings,
            bus: LiveBus::new(1024),
            changed: Notify::new(),
            state: Mutex::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Why `topic` cannot be followed now.
    fn refusal(&self, state: &State, topic: &Topic) -> Option<String> {
        if state.subscribed.len() >= MAX_SUBSCRIPTIONS {
            return Some(format!(
                "this server has {MAX_SUBSCRIPTIONS} subscriptions already, its limit; end one first"
            ));
        }
        match topic {
            Topic::Quotes(_) | Topic::Book(_) if self.ctx.router.is_none() => Some(OFFLINE.into()),
            Topic::Quotes(ids) => {
                let mut quoted = state.quoted();
                quoted.extend(ids.iter().cloned());
                (quoted.len() > MAX_QUOTED).then(|| {
                    format!("this server follows at most {MAX_QUOTED} symbols at a time; end a subscription first")
                })
            }
            Topic::Book(id) => no_book(id).or_else(|| {
                let mut booked = state.booked();
                booked.insert(id.clone());
                (booked.len() > MAX_BOOKS).then(|| {
                    format!("this server follows at most {MAX_BOOKS} order books at a time; end a subscription first")
                })
            }),
            Topic::Runs | Topic::Risk => None,
        }
    }

    /// Must be called inside a Tokio runtime.
    pub(crate) fn subscribe(self: &Arc<Self>, topic: Topic) -> Result<Subscription, String> {
        let mut state = self.lock();
        if let Some(why) = self.refusal(&state, &topic) {
            return Err(why);
        }
        let events = self.bus.subscribe();
        let id = state.next;
        state.next += 1;
        state.subscribed.insert(id, topic.clone());
        if !std::mem::replace(&mut state.driving, true) {
            tokio::spawn(Arc::clone(self).drive());
        }
        drop(state);
        self.changed.notify_one();
        Ok(Subscription {
            hub: Arc::clone(self),
            id,
            topic,
            events,
        })
    }

    fn publish(&self, event: BusEvent) {
        // Without a listener there is nobody to tell.
        let _ = self.bus.publish(event);
    }

    fn tell(&self, what: impl Into<String>) {
        self.publish(BusEvent::Changed { what: what.into() });
    }

    /// Feed the subscriptions until there are none.
    async fn drive(self: Arc<Self>) {
        let mut feed: Option<Feed> = None;
        let mut books: BTreeMap<InstrumentId, Task> = BTreeMap::new();
        let mut risk: Option<Result<RiskLimits, String>> = None;
        let mut running: Option<Value> = None;
        let mut restart_at: Option<tokio::time::Instant> = None;
        let mut check = tokio::time::interval(CHECK_EVERY.min(self.settings.min_gap));
        check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let (quoted, booked, runs_followed, risk_followed) = {
                let mut state = self.lock();
                if state.subscribed.is_empty() {
                    *state = State {
                        next: state.next,
                        ..State::default()
                    };
                    return;
                }
                let (quoted, booked) = (state.quoted(), state.booked());
                state.quotes.retain(|id, _| quoted.contains(id));
                state.books.retain(|id, _| booked.contains(id));
                state.aged.retain(|id| quoted.contains(id));
                (
                    quoted,
                    booked,
                    state.follows(&Topic::Runs),
                    state.follows(&Topic::Risk),
                )
            };
            // What nobody follows any more stops at once; the rest waits a moment for other changes.
            books.retain(|id, _| booked.contains(id));
            if quoted.is_empty() {
                feed = None;
            }
            let fed = feed.as_ref().map(|f| f.ids.clone()).unwrap_or_default();
            if fed == quoted && books.len() == booked.len() {
                restart_at = None;
            } else {
                let now = tokio::time::Instant::now();
                if *restart_at.get_or_insert(now + self.settings.gather) <= now {
                    restart_at = None;
                    if fed != quoted {
                        // The old sockets close before the new ones open.
                        drop(feed.take());
                        feed = self.start_feed(quoted);
                    }
                    for id in booked {
                        books
                            .entry(id.clone())
                            .or_insert_with(|| Task(tokio::spawn(Arc::clone(&self).poll_book(id))));
                    }
                }
            }

            tokio::select! {
                event = next_event(&mut feed) => {
                    if let Some(feed) = &feed {
                        self.save_states(feed);
                    }
                    self.publish(BusEvent::Market(event));
                }
                () = self.changed.notified() => {}
                () = wait_until(restart_at) => {}
                _ = check.tick() => {
                    if let Some(feed) = &feed {
                        self.save_states(feed);
                    }
                    self.look_at_books();
                    // The first look is told too: something may have changed since the app read it.
                    if risk_followed {
                        self.look_at_risk(&mut risk);
                    } else {
                        risk = None;
                    }
                    if runs_followed {
                        let now = Some(runs::list(&runs::dir_beside(&self.ctx.paper_db_path)));
                        if running != now {
                            running = now;
                            self.tell(RUNS_CHANGED);
                        }
                    } else {
                        running = None;
                    }
                }
            }
        }
    }

    fn start_feed(&self, ids: BTreeSet<InstrumentId>) -> Option<Feed> {
        let router = Arc::new(self.ctx.router.clone()?);
        let list: Vec<InstrumentId> = ids.iter().cloned().collect();
        let (live, events) = LiveFeed::start(&list, router, self.settings.live.clone());
        Some(Feed { ids, live, events })
    }

    /// Keep the newest state of each symbol, and tell when one became late or answers again.
    fn save_states(&self, feed: &Feed) {
        let mut turned = Vec::new();
        {
            let mut state = self.lock();
            let now_ns = stockwise_venues::history::now_ns();
            for mut now in feed.live.states() {
                let id = now.instrument.clone();
                let traded = now.latest.as_ref().map(|t| t.ts_ns);
                if traded.is_some_and(|at| (now_ns - at) / 1_000_000_000 > LATE_SECS) {
                    if state.aged.insert(id.clone()) {
                        turned.push(quote_key(&id));
                    }
                } else if traded.is_some() {
                    state.aged.remove(&id);
                }
                if let Some(before) = state.quotes.get(&id) {
                    // A feed that has just been restarted knows no price yet, and has not failed yet.
                    if now.latest.is_none() {
                        now.latest = before.latest.clone();
                        if now.error.is_none() {
                            now.error = before.error.clone();
                            now.stale |= before.stale;
                        }
                    }
                    if (before.stale, before.error.is_some()) != (now.stale, now.error.is_some()) {
                        turned.push(quote_key(&id));
                    }
                } else if now.error.is_some() {
                    turned.push(quote_key(&id));
                }
                state.quotes.insert(id, now);
            }
        }
        turned.into_iter().for_each(|what| self.tell(what));
    }

    fn look_at_risk(&self, last: &mut Option<Result<RiskLimits, String>>) {
        let now = self.ctx.limits();
        if last.as_ref() == Some(&now) {
            return;
        }
        let was_off = !matches!(last, Some(Ok(limits)) if limits.kill_switch_armed);
        *last = Some(now.clone());
        match now {
            Ok(limits) if was_off && limits.kill_switch_armed => {
                self.publish(BusEvent::KillSwitch {
                    reason: "turned on in the settings file".into(),
                });
            }
            _ => self.tell(RISK_CHANGED),
        }
    }

    async fn poll_book(self: Arc<Self>, id: InstrumentId) {
        let Some(router) = self.ctx.router.clone() else {
            return;
        };
        loop {
            let mut wait = self.settings.book_poll;
            let fetched = router.fetch_book(&id, BOOK_DEPTH).await;
            if let Err(VenueError::RateLimited { retry_after_ms, .. }) = &fetched {
                wait = wait.max(Duration::from_millis(retry_after_ms.unwrap_or(10_000)));
            }
            self.on_book(&id, fetched);
            tokio::time::sleep(wait).await;
        }
    }

    fn on_book(&self, id: &InstrumentId, fetched: Result<OrderBookL2, VenueError>) {
        let event = {
            let mut state = self.lock();
            // The last app may have left while the venue was asked.
            if !state.follows(&Topic::Book(id.clone())) {
                return;
            }
            let book = state.books.entry(id.clone()).or_default();
            match fetched {
                Ok(new) => {
                    // An app may have read that it is late before it was told so.
                    let late = book.late(self.settings.book_poll).is_some();
                    let failed = book.error.take().is_some();
                    book.told_late = false;
                    let same = book
                        .latest
                        .as_ref()
                        .is_some_and(|old| (&old.bids, &old.asks) == (&new.bids, &new.asks));
                    book.answered_at = Some(Instant::now());
                    book.latest = Some(new.clone());
                    (failed || late || !same)
                        .then_some(BusEvent::Market(MarketEvent::BookSnapshot(new)))
                }
                Err(e) => {
                    let first = book.error.replace(e.to_string()).is_none();
                    book.told_late = true;
                    first.then(|| BusEvent::Changed { what: book_key(id) })
                }
            }
        };
        if let Some(event) = event {
            self.publish(event);
        }
    }

    /// Tell once of each book that became late because its venue takes long to answer.
    fn look_at_books(&self) {
        let mut turned = Vec::new();
        for (id, book) in &mut self.lock().books {
            if !book.told_late && book.late(self.settings.book_poll).is_some() {
                book.told_late = true;
                turned.push(book_key(id));
            }
        }
        turned.into_iter().for_each(|what| self.tell(what));
    }

    /// What the resource shows now: the state of the running feed, or one request without one.
    pub(crate) async fn read(&self, topic: &Topic) -> Value {
        match topic {
            Topic::Risk => self.risk(),
            Topic::Runs => {
                let mut value = runs::list(&runs::dir_beside(&self.ctx.paper_db_path));
                value["disclaimer"] = json!(DISCLAIMER);
                value
            }
            Topic::Book(id) => self.book(id).await,
            Topic::Quotes(ids) => self.quotes(ids).await,
        }
    }

    fn risk(&self) -> Value {
        let limits = self.ctx.limits();
        json!({
            "limits": limits.as_ref().ok(),
            "error": limits.as_ref().err(),
            "backtest_allow_short": self.ctx.allow_short,
            "disclaimer": DISCLAIMER,
        })
    }

    async fn book(&self, id: &InstrumentId) -> Value {
        let missing = |available: bool, note: String| {
            json!({
                "symbol": id.to_string(),
                "book_available": available,
                "late": available,
                "note": note,
                "disclaimer": DISCLAIMER,
            })
        };
        if let Some(why) = no_book(id) {
            return missing(false, why);
        }
        let Some(router) = &self.ctx.router else {
            return missing(false, OFFLINE.into());
        };
        let known = {
            let state = self.lock();
            state.books.get(id).map(|b| {
                let note = b.late(self.settings.book_poll).map(|at| {
                    let why = b.error.as_deref().unwrap_or("the venue does not answer");
                    format!("this book is {} seconds old: {why}", at.elapsed().as_secs())
                });
                (b.latest.clone(), note, b.error.clone())
            })
        };
        let (book, note) = match known {
            Some((Some(book), note, _)) => (book, note),
            Some((None, _, Some(error))) => return missing(true, error),
            _ => match router.fetch_book(id, BOOK_DEPTH).await {
                Ok(book) => (book, None),
                Err(e) => return missing(true, e.to_string()),
            },
        };
        let mut value = book_to_json(&book);
        value["book_available"] = json!(true);
        value["late"] = json!(note.is_some());
        value["note"] = json!(note);
        value
    }

    async fn quotes(&self, ids: &[InstrumentId]) -> Value {
        let mut rows = vec![Value::Null; ids.len()];
        let mut fetches = JoinSet::new();
        for (n, id) in ids.iter().enumerate() {
            let Some(router) = self.ctx.router.clone() else {
                rows[n] = no_price(id, OFFLINE);
                continue;
            };
            let (saved, listing) = {
                let state = self.lock();
                let listing = state.listings.get(id);
                let listing = listing.filter(|(until, _)| *until > Instant::now());
                (
                    state.quotes.get(id).cloned(),
                    listing.map(|(_, l)| l.clone()),
                )
            };
            let id = id.clone();
            fetches.spawn(async move { (n, quote_row(&router, &id, saved, listing).await) });
        }
        while let Some(done) = fetches.join_next().await {
            let Ok((n, (row, looked_up))) = done else {
                continue;
            };
            rows[n] = row;
            let mut state = self.lock();
            // Kept only while the feed runs, so that it cannot grow without end.
            if let Some(kept) = looked_up.filter(|_| state.quotes.contains_key(&ids[n])) {
                state.listings.insert(ids[n].clone(), kept);
            }
        }
        json!({
            "quotes": rows,
            "note": "`late` is true when a price is old or its feed does not answer; `late_note` says why. Say so with the price.",
            "disclaimer": DISCLAIMER,
        })
    }
}

async fn wait_until(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

async fn next_event(feed: &mut Option<Feed>) -> MarketEvent {
    if let Some(feed) = feed
        && let Some(event) = feed.events.recv().await
    {
        return event;
    }
    std::future::pending().await
}

fn no_price(id: &InstrumentId, why: &str) -> Value {
    json!({
        "instrument": id.to_string(),
        "last": null,
        "late": true,
        "late_note": format!("no price: {why}"),
    })
}

/// One quote, and the listing with the time it is good until, when it was looked up here.
async fn quote_row(
    router: &KeylessRouter,
    id: &InstrumentId,
    saved: Option<SymbolState>,
    listing: Option<Listing>,
) -> (Value, Option<(Instant, Listing)>) {
    let Some(saved) = saved else {
        return match quote::quote(router, id).await {
            Ok((tick, about)) => {
                let mut row = tick_to_json(&tick);
                if let Some(map) = row.as_object_mut() {
                    map.extend(about);
                }
                row["feed"] = json!("asked once");
                (with_late(row, None), None)
            }
            Err(e) => (no_price(id, &e.to_string()), None),
        };
    };
    let failure = saved.error.as_ref().map(ToString::to_string);
    let Some(tick) = &saved.latest else {
        let why = failure.unwrap_or_else(|| "the feed has just started".into());
        return (no_price(id, &why), None);
    };
    let mut looked_up = None;
    let listing = match listing {
        Some(listing) => listing,
        None if id.is_crypto_pair() => Listing::default(),
        None => {
            let (listing, ttl) = match router.fetch_listing(id).await {
                Ok(listing) => (listing, LISTING_TTL),
                Err(_) => (Listing::default(), LISTING_RETRY),
            };
            looked_up = Some((Instant::now() + ttl, listing.clone()));
            listing
        }
    };
    let mut row = tick_to_json(tick);
    let now = stockwise_venues::history::now_ns();
    if let Some(map) = row.as_object_mut() {
        map.extend(quote::describe(id, tick, &listing, now));
    }
    row["feed"] = json!(match saved.status {
        SymbolStatus::Streaming => "streaming",
        SymbolStatus::Polling => "polled",
        SymbolStatus::Connecting => "connecting",
    });
    let late = match failure {
        Some(e) => Some(format!("the price feed does not answer: {e}")),
        None => saved
            .stale
            .then(|| "the price feed has stopped answering".to_string()),
    };
    (with_late(row, late), looked_up)
}

fn with_late(mut row: Value, why: Option<String>) -> Value {
    let age = row["age_seconds"].as_i64().unwrap_or(0);
    let why = why.or_else(|| {
        (row["market_open"] == true && age > LATE_SECS).then(|| {
            format!(
                "the market is open, but this price is {age} seconds old: the free feed is late or nobody traded"
            )
        })
    });
    row["late"] = json!(why.is_some());
    row["late_note"] = json!(why);
    row
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_uri_names_a_topic_or_says_what_is_wrong() {
        let id = |s: &str| s.parse::<InstrumentId>().unwrap();
        let watch = [id("AAPL")];
        let topic = |uri: &str| parse(uri, &watch);
        assert_eq!(topic(RISK_URI), Some(Ok(Topic::Risk)));
        assert_eq!(topic(RUNS_URI), Some(Ok(Topic::Runs)));
        let quotes = |ids: &[&str]| Some(Ok(Topic::Quotes(ids.iter().map(|s| id(s)).collect())));
        assert_eq!(topic(QUOTES_URI), quotes(&["AAPL"]));
        assert_eq!(
            topic("stockwise://streams/quotes?symbols=%5ENSEI,M%26M.NS,%5ENSEI"),
            quotes(&["^NSEI", "M&M.NS"])
        );
        assert_eq!(
            topic("stockwise://streams/orderbook/COINBASE%3ABTC-USD"),
            Some(Ok(Topic::Book(id("COINBASE:BTC-USD"))))
        );
        assert_eq!(topic("stockwise://streams/quotesX"), None);
        assert_eq!(topic("stockwise://paper/positions"), None);
        for bad in [
            "stockwise://streams/quotes?symbols=",
            "stockwise://streams/quotes?symbols=A%0AB",
            "stockwise://streams/quotes?symbols=%E2%80%AEAAPL",
            "stockwise://streams/orderbook/",
            "stockwise://streams/orderbook/MOON:BTC",
        ] {
            assert!(matches!(topic(bad), Some(Err(_))), "{bad}");
        }
        assert!(matches!(parse(QUOTES_URI, &[]), Some(Err(_))));
        let many: Vec<String> = (0..=MAX_SYMBOLS).map(|n| format!("S{n}")).collect();
        let many = format!("{QUOTES_URI}?symbols={}", many.join(","));
        assert!(matches!(topic(&many), Some(Err(why)) if why.contains("at most")));
    }
}
