//! Unified WebSocket event bus, reference-counted upstream subscription manager,
//! priority-tiered stream-vs-poll budgeter, and tick staleness watchdog.

use crate::state::{decimal_to_f64, instrument_to_openalgo, price_to_f64};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use stockwise_types::{InstrumentId, OrderBookL2, Tick};
use tokio::sync::{broadcast, mpsc};

/// Default maximum upstream WebSocket symbol subscriptions before demoting lower tiers to REST polling.
pub const DEFAULT_MAX_WS_SYMBOLS: usize = 500;

/// Default tick staleness threshold in nanoseconds (30 seconds).
pub const DEFAULT_STALE_AFTER_NS: i64 = 30 * 1_000_000_000;

/// Broadcast channel buffer capacity.
pub const DEFAULT_BUS_CAPACITY: usize = 1024;

/// Subscription stream mode (matches OpenAlgo numeric modes 1=LTP, 2=QUOTE, 3=DEPTH).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum StreamMode {
    /// Mode 1: last traded price only.
    Ltp = 1,
    /// Mode 2: full L1 quote (LTP, bid, ask, volume).
    Quote = 2,
    /// Mode 3: L2 depth of market snapshot.
    Depth = 3,
}

impl StreamMode {
    /// Parse from OpenAlgo numeric code (`1`, `2`, `3`) or string (`"LTP"`, `"QUOTE"`, `"DEPTH"`).
    #[must_use]
    pub fn from_value(v: Option<&Value>) -> Self {
        match v {
            Some(Value::Number(n)) => match n.as_u64() {
                Some(2) => Self::Quote,
                Some(3) => Self::Depth,
                _ => Self::Ltp,
            },
            Some(Value::String(s)) => match s.trim().to_ascii_uppercase().as_str() {
                "QUOTE" | "2" => Self::Quote,
                "DEPTH" | "3" => Self::Depth,
                _ => Self::Ltp,
            },
            _ => Self::Ltp,
        }
    }
}

/// Priority tier for upstream WebSocket symbol budget protection.
///
/// Lower discriminant = higher priority (`P0 < P1 < P2`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub enum SubPriority {
    /// Active execution, open positions, GTT/OCO/TSL & MTM RMS — never evicted.
    P0 = 0,
    /// Active TUI / Web watchlist & scalping pane.
    #[default]
    P1 = 1,
    /// Background scanners & heavy analytics — served via budgeted REST poll when tight.
    P2 = 2,
}

impl SubPriority {
    /// Parse from string (`"P0"`, `"P1"`, `"P2"`, or aliases `"execution"`, `"watchlist"`, `"analytics"`).
    #[must_use]
    pub fn from_str_lossy(s: Option<&str>) -> Self {
        match s.map(|v| v.trim().to_ascii_uppercase()).as_deref() {
            Some("P0" | "EXECUTION" | "RMS" | "CRITICAL") => Self::P0,
            Some("P2" | "ANALYTICS" | "SCANNER" | "POLL") => Self::P2,
            _ => Self::P1,
        }
    }
}

/// Native StockWise system event channels multiplexed over the same WebSocket connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SystemChannel {
    /// Order placement, fill, cancel, and reject updates.
    OrderUpdate,
    /// Kill switch, daily loss limit, mode changes, and `feed_stale` alerts.
    Risk,
    /// Inbound webhook traffic and RiskGate verdicts.
    Webhooks,
    /// Approval queue updates (`#700`).
    Proposals,
    /// Historify bulk vault sync progress (`#764`).
    Sync,
    /// Optional active-symbol sync between `stockwise tui` and `serve --ui`.
    Workspace,
}

impl SystemChannel {
    /// Parse channel name from a client subscribe message.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "order_update" | "order_updates" | "orders" => Some(Self::OrderUpdate),
            "risk" => Some(Self::Risk),
            "webhooks" | "webhook" => Some(Self::Webhooks),
            "proposals" | "proposal" => Some(Self::Proposals),
            "sync" | "historify" => Some(Self::Sync),
            "workspace" => Some(Self::Workspace),
            _ => None,
        }
    }

    /// Canonical lowercase wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OrderUpdate => "order_update",
            Self::Risk => "risk",
            Self::Webhooks => "webhooks",
            Self::Proposals => "proposals",
            Self::Sync => "sync",
            Self::Workspace => "workspace",
        }
    }
}

/// Decision returned by [`SubscriptionManager::subscribe`] telling the upstream driver how to react.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubDecision {
    /// Symbol is already streaming on the upstream WS; local ref-count incremented.
    AlreadyStreaming,
    /// Slot available; subscribe this symbol on the upstream WS.
    StreamUpstream { instrument: InstrumentId },
    /// Budget full; evicted a lower-priority symbol to REST polling so this higher-priority symbol can stream.
    StreamWithEviction {
        instrument: InstrumentId,
        evicted: InstrumentId,
    },
    /// Budget full (or incoming tier is `P2` with no spare room); serve via budgeted REST polling.
    PollRest { instrument: InstrumentId },
}

/// Command emitted to an upstream broker/feed driver when reference counts cross zero or priority shifts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpstreamCommand {
    /// Subscribe `instrument` on the upstream WebSocket connection.
    Subscribe(InstrumentId),
    /// Unsubscribe `instrument` on the upstream WebSocket connection (ref-count reached 0).
    Unsubscribe(InstrumentId),
}

struct SymbolEntry {
    clients: BTreeMap<u64, (SubPriority, StreamMode)>,
    on_ws: bool,
}

impl SymbolEntry {
    fn highest_priority(&self) -> SubPriority {
        self.clients
            .values()
            .map(|(p, _)| *p)
            .min()
            .unwrap_or(SubPriority::P2)
    }

    fn highest_mode(&self) -> StreamMode {
        self.clients
            .values()
            .map(|(_, m)| *m)
            .max()
            .unwrap_or(StreamMode::Ltp)
    }
}

/// Snapshot of active WS multiplexer state (served by `GET /api/v2/ws/status`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WsStatusSnapshot {
    pub active_clients: usize,
    pub max_ws_symbols: usize,
    pub streaming_symbols: usize,
    pub polled_symbols: usize,
    pub p0_symbols: usize,
    pub stale_symbols: Vec<String>,
}

/// Reference-counted, priority-tiered subscription manager protecting upstream broker WS symbol budgets.
pub struct SubscriptionManager {
    max_ws_symbols: usize,
    entries: BTreeMap<InstrumentId, SymbolEntry>,
    connected_clients: BTreeSet<u64>,
    upstream_tx: Option<mpsc::UnboundedSender<UpstreamCommand>>,
}

impl SubscriptionManager {
    /// Create a new manager capped at `max_ws_symbols` concurrent upstream WS symbols.
    #[must_use]
    pub fn new(max_ws_symbols: usize) -> Self {
        Self {
            max_ws_symbols: max_ws_symbols.max(1),
            entries: BTreeMap::new(),
            connected_clients: BTreeSet::new(),
            upstream_tx: None,
        }
    }

    /// Attach an upstream driver command channel to receive ref-count Subscribe/Unsubscribe commands.
    pub fn set_upstream_sender(&mut self, tx: mpsc::UnboundedSender<UpstreamCommand>) {
        self.upstream_tx = Some(tx);
    }

    /// Mark a local client connected.
    pub fn register_client(&mut self, client_id: u64) {
        self.connected_clients.insert(client_id);
    }

    /// Subscribe `client_id` to `instrument` with `priority` and `mode`.
    pub fn subscribe(
        &mut self,
        client_id: u64,
        instrument: InstrumentId,
        priority: SubPriority,
        mode: StreamMode,
    ) -> SubDecision {
        self.connected_clients.insert(client_id);

        if self.entries.contains_key(&instrument) {
            let (was_on_ws, new_prio) = {
                let entry = self.entries.get_mut(&instrument).expect("entry exists");
                let was_on_ws = entry.on_ws;
                entry.clients.insert(client_id, (priority, mode));
                (was_on_ws, entry.highest_priority())
            };
            if was_on_ws {
                return SubDecision::AlreadyStreaming;
            }
            // Symbol was on REST poll; check if a higher priority request can promote it.
            if self.ws_count() < self.max_ws_symbols {
                if let Some(entry) = self.entries.get_mut(&instrument) {
                    entry.on_ws = true;
                }
                self.send_upstream(UpstreamCommand::Subscribe(instrument.clone()));
                return SubDecision::StreamUpstream { instrument };
            }
            if let Some(evict_id) = self.find_evictable(new_prio) {
                if let Some(ev) = self.entries.get_mut(&evict_id) {
                    ev.on_ws = false;
                }
                if let Some(curr) = self.entries.get_mut(&instrument) {
                    curr.on_ws = true;
                }
                self.send_upstream(UpstreamCommand::Unsubscribe(evict_id.clone()));
                self.send_upstream(UpstreamCommand::Subscribe(instrument.clone()));
                return SubDecision::StreamWithEviction {
                    instrument,
                    evicted: evict_id,
                };
            }
            return SubDecision::PollRest { instrument };
        }

        let mut clients = BTreeMap::new();
        clients.insert(client_id, (priority, mode));

        if self.ws_count() < self.max_ws_symbols {
            self.entries.insert(
                instrument.clone(),
                SymbolEntry {
                    clients,
                    on_ws: true,
                },
            );
            self.send_upstream(UpstreamCommand::Subscribe(instrument.clone()));
            return SubDecision::StreamUpstream { instrument };
        }

        // Budget is full: try evicting a strictly lower-priority symbol (never P0).
        if let Some(evict_id) = self.find_evictable(priority) {
            if let Some(ev) = self.entries.get_mut(&evict_id) {
                ev.on_ws = false;
            }
            self.entries.insert(
                instrument.clone(),
                SymbolEntry {
                    clients,
                    on_ws: true,
                },
            );
            self.send_upstream(UpstreamCommand::Unsubscribe(evict_id.clone()));
            self.send_upstream(UpstreamCommand::Subscribe(instrument.clone()));
            return SubDecision::StreamWithEviction {
                instrument,
                evicted: evict_id,
            };
        }

        self.entries.insert(
            instrument.clone(),
            SymbolEntry {
                clients,
                on_ws: false,
            },
        );
        SubDecision::PollRest { instrument }
    }

    /// Unsubscribe `client_id` from `instrument`. Returns `true` if upstream WS unsubscribed.
    pub fn unsubscribe(&mut self, client_id: u64, instrument: &InstrumentId) -> bool {
        let mut removed_ws = false;
        let remove_entry = if let Some(entry) = self.entries.get_mut(instrument) {
            entry.clients.remove(&client_id);
            if entry.clients.is_empty() {
                removed_ws = entry.on_ws;
                true
            } else {
                false
            }
        } else {
            false
        };

        if remove_entry {
            self.entries.remove(instrument);
            if removed_ws {
                self.send_upstream(UpstreamCommand::Unsubscribe(instrument.clone()));
            }
            self.try_promote_polled();
        }
        removed_ws
    }

    /// Remove all subscriptions held by a disconnecting client. Returns instruments unsubscribed upstream.
    pub fn remove_client(&mut self, client_id: u64) -> Vec<InstrumentId> {
        self.connected_clients.remove(&client_id);
        let instruments: Vec<InstrumentId> = self.entries.keys().cloned().collect();
        let mut unsubbed = Vec::new();
        for inst in instruments {
            if self.unsubscribe(client_id, &inst) {
                unsubbed.push(inst);
            }
        }
        unsubbed
    }

    /// Currently active WS streaming symbols.
    #[must_use]
    pub fn streaming_symbols(&self) -> Vec<InstrumentId> {
        self.entries
            .iter()
            .filter(|(_, e)| e.on_ws)
            .map(|(k, _)| k.clone())
            .collect()
    }

    /// Symbols currently demoted to REST polling.
    #[must_use]
    pub fn polled_symbols(&self) -> Vec<InstrumentId> {
        self.entries
            .iter()
            .filter(|(_, e)| !e.on_ws)
            .map(|(k, _)| k.clone())
            .collect()
    }

    /// Highest mode currently requested for `instrument`, if subscribed.
    #[must_use]
    pub fn mode_for(&self, instrument: &InstrumentId) -> Option<StreamMode> {
        self.entries.get(instrument).map(SymbolEntry::highest_mode)
    }

    /// Number of clients subscribed to `instrument`.
    #[must_use]
    pub fn ref_count(&self, instrument: &InstrumentId) -> usize {
        self.entries.get(instrument).map_or(0, |e| e.clients.len())
    }

    /// Produce a status snapshot (stale list populated by caller).
    #[must_use]
    pub fn snapshot(&self, stale_symbols: Vec<String>) -> WsStatusSnapshot {
        let streaming = self.entries.values().filter(|e| e.on_ws).count();
        let polled = self.entries.len().saturating_sub(streaming);
        let p0 = self
            .entries
            .values()
            .filter(|e| e.highest_priority() == SubPriority::P0)
            .count();
        WsStatusSnapshot {
            active_clients: self.connected_clients.len(),
            max_ws_symbols: self.max_ws_symbols,
            streaming_symbols: streaming,
            polled_symbols: polled,
            p0_symbols: p0,
            stale_symbols,
        }
    }

    fn ws_count(&self) -> usize {
        self.entries.values().filter(|e| e.on_ws).count()
    }

    /// Find an evictable symbol on WS with strictly lower priority (higher discriminant) than `incoming`.
    /// Never returns a `P0` symbol.
    fn find_evictable(&self, incoming: SubPriority) -> Option<InstrumentId> {
        if incoming == SubPriority::P2 {
            return None;
        }
        self.entries
            .iter()
            .filter(|(_, e)| e.on_ws)
            .map(|(id, e)| (id, e.highest_priority()))
            .filter(|(_, p)| *p != SubPriority::P0 && *p > incoming)
            .max_by_key(|(_, p)| *p)
            .map(|(id, _)| id.clone())
    }

    fn try_promote_polled(&mut self) {
        if self.ws_count() >= self.max_ws_symbols {
            return;
        }
        let next = self
            .entries
            .iter()
            .filter(|(_, e)| !e.on_ws)
            .min_by_key(|(_, e)| e.highest_priority())
            .map(|(id, _)| id.clone());
        if let Some(inst) = next
            && let Some(entry) = self.entries.get_mut(&inst)
        {
            entry.on_ws = true;
            self.send_upstream(UpstreamCommand::Subscribe(inst));
        }
    }

    fn send_upstream(&self, cmd: UpstreamCommand) {
        if let Some(tx) = &self.upstream_tx {
            let _ = tx.send(cmd);
        }
    }
}

struct FreshnessEntry {
    last_received_ns: i64,
    stale_emitted: bool,
}

/// Tracks tick freshness per instrument and raises `feed_stale` once per silent stall transition.
pub struct StalenessTracker {
    stale_after_ns: i64,
    seen: BTreeMap<InstrumentId, FreshnessEntry>,
}

impl StalenessTracker {
    /// Create a tracker that marks a feed stale after `stale_after_ns` of silence.
    #[must_use]
    pub fn new(stale_after_ns: i64) -> Self {
        Self {
            stale_after_ns: stale_after_ns.max(1_000_000),
            seen: BTreeMap::new(),
        }
    }

    /// Record a freshly received tick and clear any previous stale state. Returns tick age in ms.
    pub fn record_tick(&mut self, instrument: InstrumentId, source_ts_ns: i64, now_ns: i64) -> i64 {
        self.seen.insert(
            instrument,
            FreshnessEntry {
                last_received_ns: now_ns,
                stale_emitted: false,
            },
        );
        (now_ns.saturating_sub(source_ts_ns)).max(0) / 1_000_000
    }

    /// Check whether `instrument` has received a tick within `stale_after_ns`.
    #[must_use]
    pub fn is_fresh(&self, instrument: &InstrumentId, now_ns: i64) -> bool {
        let Some(entry) = self.seen.get(instrument) else {
            return false;
        };
        !entry.stale_emitted && now_ns.saturating_sub(entry.last_received_ns) <= self.stale_after_ns
    }

    /// Refuse execution if `instrument` has gone stale since its last recorded tick.
    pub fn ensure_fresh_for_execution(
        &self,
        instrument: &InstrumentId,
        now_ns: i64,
    ) -> Result<(), String> {
        let Some(entry) = self.seen.get(instrument) else {
            // Never streamed via WS yet; REST quote check handles non-streamed symbols.
            return Ok(());
        };
        let age_ns = now_ns.saturating_sub(entry.last_received_ns);
        if entry.stale_emitted || age_ns > self.stale_after_ns {
            let age_secs = age_ns.max(0) / 1_000_000_000;
            return Err(format!(
                "feed for {instrument} is stale ({age_secs}s since last update); refusing execution"
            ));
        }
        Ok(())
    }

    /// Scan all tracked instruments and return any that newly crossed the staleness threshold.
    pub fn sweep_newly_stale(&mut self, now_ns: i64) -> Vec<(InstrumentId, i64)> {
        let mut stale = Vec::new();
        for (inst, entry) in &mut self.seen {
            let age_ns = now_ns.saturating_sub(entry.last_received_ns);
            if !entry.stale_emitted && age_ns > self.stale_after_ns {
                entry.stale_emitted = true;
                stale.push((inst.clone(), age_ns / 1_000_000));
            }
        }
        stale
    }

    /// Currently stale instrument names.
    #[must_use]
    pub fn stale_symbols(&self, now_ns: i64) -> Vec<String> {
        self.seen
            .iter()
            .filter(|(_, e)| {
                e.stale_emitted || now_ns.saturating_sub(e.last_received_ns) > self.stale_after_ns
            })
            .map(|(k, _)| k.to_string())
            .collect()
    }
}

/// Optional sink hook for recording live ticks into the `.swv` CRC32 vault.
pub trait TickRecorder: Send + Sync {
    /// Persist or buffer a tick received by the multiplexer.
    fn record(&self, tick: &Tick);
}

/// Event fanned out to all subscribed WebSocket clients over `EventHub`.
#[derive(Debug, Clone)]
pub enum WsEvent {
    /// Market-data tick (filtered by client symbol subscription & stream mode).
    Tick {
        instrument: InstrumentId,
        age_ms: i64,
        ts_ns: i64,
        ltp: f64,
        bid: Option<f64>,
        ask: Option<f64>,
        volume: f64,
    },
    /// Level-2 depth snapshot.
    Depth {
        instrument: InstrumentId,
        ts_ns: i64,
        bids: Vec<(f64, f64)>,
        asks: Vec<(f64, f64)>,
    },
    /// System channel event (`order_update`, `risk`, `webhooks`, `proposals`, `sync`, `workspace`).
    System {
        channel: SystemChannel,
        ts_ns: i64,
        payload: Value,
    },
}

impl WsEvent {
    /// Serialize this event into its OpenAlgo-compatible wire JSON string for `client_mode`.
    #[must_use]
    pub fn to_wire_json(&self, client_mode: StreamMode) -> Value {
        match self {
            Self::Tick {
                instrument,
                age_ms,
                ts_ns,
                ltp,
                bid,
                ask,
                volume,
            } => {
                let (exchange, symbol) = instrument_to_openalgo(instrument);
                match client_mode {
                    StreamMode::Ltp => json!({
                        "type": "market_data",
                        "mode": 1,
                        "symbol": symbol,
                        "exchange": exchange,
                        "ltp": ltp,
                        "ts_ns": ts_ns,
                        "age_ms": age_ms,
                    }),
                    StreamMode::Quote | StreamMode::Depth => json!({
                        "type": "market_data",
                        "mode": 2,
                        "symbol": symbol,
                        "exchange": exchange,
                        "ltp": ltp,
                        "bid": bid.unwrap_or(*ltp),
                        "ask": ask.unwrap_or(*ltp),
                        "volume": volume,
                        "ts_ns": ts_ns,
                        "age_ms": age_ms,
                    }),
                }
            }
            Self::Depth {
                instrument,
                ts_ns,
                bids,
                asks,
            } => {
                let (exchange, symbol) = instrument_to_openalgo(instrument);
                let bids_json: Vec<Value> = bids
                    .iter()
                    .map(|(p, q)| json!({"price": p, "quantity": q}))
                    .collect();
                let asks_json: Vec<Value> = asks
                    .iter()
                    .map(|(p, q)| json!({"price": p, "quantity": q}))
                    .collect();
                json!({
                    "type": "market_data",
                    "mode": 3,
                    "symbol": symbol,
                    "exchange": exchange,
                    "bids": bids_json,
                    "asks": asks_json,
                    "ts_ns": ts_ns,
                })
            }
            Self::System {
                channel,
                ts_ns,
                payload,
            } => json!({
                "type": channel.as_str(),
                "channel": channel.as_str(),
                "ts_ns": ts_ns,
                "data": payload,
            }),
        }
    }
}

/// Shared in-process WebSocket multiplexer hub.
pub struct EventHub {
    tx: broadcast::Sender<WsEvent>,
    pub subs: Mutex<SubscriptionManager>,
    pub staleness: Mutex<StalenessTracker>,
    recorder: Mutex<Option<Arc<dyn TickRecorder>>>,
    next_client_id: Mutex<u64>,
}

impl EventHub {
    /// Construct a new `EventHub` with the specified symbol cap and staleness threshold.
    #[must_use]
    pub fn new(max_ws_symbols: usize, stale_after_ns: i64) -> Arc<Self> {
        let (tx, _) = broadcast::channel(DEFAULT_BUS_CAPACITY);
        Arc::new(Self {
            tx,
            subs: Mutex::new(SubscriptionManager::new(max_ws_symbols)),
            staleness: Mutex::new(StalenessTracker::new(stale_after_ns)),
            recorder: Mutex::new(None),
            next_client_id: Mutex::new(0),
        })
    }

    /// Construct an `EventHub` with production defaults (`500` symbols, `30s` staleness).
    #[must_use]
    pub fn default_hub() -> Arc<Self> {
        Self::new(DEFAULT_MAX_WS_SYMBOLS, DEFAULT_STALE_AFTER_NS)
    }

    /// Allocate a unique local WS client identifier.
    pub fn next_client_id(&self) -> u64 {
        let mut g = self.next_client_id.lock().expect("client id lock");
        *g = g.saturating_add(1);
        *g
    }

    /// Subscribe to the raw broadcast stream.
    #[must_use]
    pub fn subscribe_events(&self) -> broadcast::Receiver<WsEvent> {
        self.tx.subscribe()
    }

    /// Attach an optional `.swv` tick recorder hook.
    pub fn set_tick_recorder(&self, recorder: Arc<dyn TickRecorder>) {
        *self.recorder.lock().expect("recorder lock") = Some(recorder);
    }

    /// Attach an upstream driver command channel to receive ref-count updates.
    pub fn set_upstream_sender(&self, tx: mpsc::UnboundedSender<UpstreamCommand>) {
        self.subs.lock().expect("subs lock").set_upstream_sender(tx);
    }

    /// Publish an incoming market tick, update freshness tracking, optionally record, and fan out.
    pub fn publish_tick(&self, tick: &Tick, now_ns: i64) {
        let age_ms = self.staleness.lock().expect("staleness lock").record_tick(
            tick.instrument.clone(),
            tick.ts_ns,
            now_ns,
        );
        if let Some(rec) = self.recorder.lock().expect("recorder lock").as_ref() {
            rec.record(tick);
        }
        let _ = self.tx.send(WsEvent::Tick {
            instrument: tick.instrument.clone(),
            age_ms,
            ts_ns: tick.ts_ns,
            ltp: price_to_f64(tick.last),
            bid: tick.bid.map(price_to_f64),
            ask: tick.ask.map(price_to_f64),
            volume: decimal_to_f64(tick.size.as_decimal()),
        });
    }

    /// Publish an incoming L2 depth snapshot to subscribers.
    pub fn publish_depth(&self, book: &OrderBookL2) {
        let bids = book
            .bids
            .iter()
            .map(|l| (price_to_f64(l.price), decimal_to_f64(l.qty.as_decimal())))
            .collect();
        let asks = book
            .asks
            .iter()
            .map(|l| (price_to_f64(l.price), decimal_to_f64(l.qty.as_decimal())))
            .collect();
        let _ = self.tx.send(WsEvent::Depth {
            instrument: book.instrument.clone(),
            ts_ns: book.ts_ns,
            bids,
            asks,
        });
    }

    /// Publish a system channel event (`order_update`, `risk`, `webhooks`, `proposals`, `sync`, `workspace`).
    pub fn publish_system(&self, channel: SystemChannel, payload: Value) {
        let ts_ns = Utc::now().timestamp_nanos_opt().unwrap_or(0);
        let _ = self.tx.send(WsEvent::System {
            channel,
            ts_ns,
            payload,
        });
    }

    /// Sweep for newly stale instruments and emit `feed_stale` events on the `risk` channel.
    pub fn sweep_stale(&self, now_ns: i64) -> Vec<(InstrumentId, i64)> {
        let newly_stale = self
            .staleness
            .lock()
            .expect("staleness lock")
            .sweep_newly_stale(now_ns);
        for (inst, age_ms) in &newly_stale {
            let (exchange, symbol) = instrument_to_openalgo(inst);
            self.publish_system(
                SystemChannel::Risk,
                json!({
                    "event": "feed_stale",
                    "instrument": inst.to_string(),
                    "symbol": symbol,
                    "exchange": exchange,
                    "age_ms": age_ms,
                }),
            );
        }
        newly_stale
    }

    /// Snapshot current multiplexer metrics for `GET /api/v2/ws/status`.
    #[must_use]
    pub fn status_snapshot(&self, now_ns: i64) -> WsStatusSnapshot {
        let stale = self
            .staleness
            .lock()
            .expect("staleness lock")
            .stale_symbols(now_ns);
        self.subs.lock().expect("subs lock").snapshot(stale)
    }
}

/// Helper computing exponential backoff duration capped at 30 seconds for upstream reconnects.
#[must_use]
pub fn reconnect_backoff(attempt: u32) -> Duration {
    let secs = 1_u64.checked_shl(attempt.min(5)).unwrap_or(30).min(30);
    Duration::from_secs(secs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use stockwise_types::{Price, Qty, SessionState};

    fn inst(sym: &str) -> InstrumentId {
        crate::state::openalgo_to_instrument("NSE", sym).unwrap()
    }

    #[test]
    fn ref_count_and_priority_eviction_protect_p0() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut mgr = SubscriptionManager::new(2);
        mgr.set_upstream_sender(tx);

        let rel = inst("RELIANCE");
        let tcs = inst("TCS");
        let infy = inst("INFY");
        let sbin = inst("SBIN");

        // Two clients subscribe to RELIANCE (P0) -> only 1 upstream Subscribe sent.
        assert_eq!(
            mgr.subscribe(1, rel.clone(), SubPriority::P0, StreamMode::Ltp),
            SubDecision::StreamUpstream {
                instrument: rel.clone()
            }
        );
        assert_eq!(
            mgr.subscribe(2, rel.clone(), SubPriority::P1, StreamMode::Quote),
            SubDecision::AlreadyStreaming
        );
        assert_eq!(mgr.ref_count(&rel), 2);
        assert_eq!(
            rx.try_recv().unwrap(),
            UpstreamCommand::Subscribe(rel.clone())
        );
        assert!(rx.try_recv().is_err());

        // TCS (P2) takes the second WS slot.
        assert_eq!(
            mgr.subscribe(3, tcs.clone(), SubPriority::P2, StreamMode::Ltp),
            SubDecision::StreamUpstream {
                instrument: tcs.clone()
            }
        );
        let _ = rx.try_recv().unwrap();

        // Budget full: another P2 goes straight to REST poll without evicting anything.
        assert_eq!(
            mgr.subscribe(4, infy.clone(), SubPriority::P2, StreamMode::Ltp),
            SubDecision::PollRest {
                instrument: infy.clone()
            }
        );

        // Budget full: a P0 (SBIN) evicts the P2 (TCS), never the P0 (RELIANCE).
        assert_eq!(
            mgr.subscribe(5, sbin.clone(), SubPriority::P0, StreamMode::Quote),
            SubDecision::StreamWithEviction {
                instrument: sbin.clone(),
                evicted: tcs.clone()
            }
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            UpstreamCommand::Unsubscribe(tcs.clone())
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            UpstreamCommand::Subscribe(sbin.clone())
        );

        // A P1 (or P0) cannot evict P0 slots once both WS slots are P0.
        let hdfc = inst("HDFCBANK");
        assert_eq!(
            mgr.subscribe(6, hdfc.clone(), SubPriority::P1, StreamMode::Ltp),
            SubDecision::PollRest { instrument: hdfc }
        );

        // Client 1 disconnecting does NOT unsubscribe RELIANCE because client 2 still holds it.
        assert!(mgr.remove_client(1).is_empty());
        assert_eq!(mgr.ref_count(&rel), 1);

        // Client 2 disconnecting DOES unsubscribe RELIANCE upstream.
        assert_eq!(mgr.remove_client(2), vec![rel.clone()]);
        assert_eq!(rx.try_recv().unwrap(), UpstreamCommand::Unsubscribe(rel));
    }

    #[test]
    fn staleness_watchdog_emits_once_and_blocks_execution() {
        let hub = EventHub::new(10, 5_000_000_000);
        let mut rx = hub.subscribe_events();
        let rel = inst("RELIANCE");
        let tick = Tick {
            instrument: rel.clone(),
            ts_ns: 10_000_000_000,
            last: Price::try_new(dec!(2500)).unwrap(),
            size: Qty::new(dec!(10)),
            bid: Some(Price::try_new(dec!(2499)).unwrap()),
            ask: Some(Price::try_new(dec!(2501)).unwrap()),
            session: SessionState::Regular,
        };
        hub.publish_tick(&tick, 10_000_000_000);
        assert!(
            hub.staleness
                .lock()
                .unwrap()
                .ensure_fresh_for_execution(&rel, 12_000_000_000)
                .is_ok()
        );
        let _ = rx.try_recv().unwrap(); // tick event

        // Cross threshold -> newly stale emits risk event once.
        let stale = hub.sweep_stale(16_000_000_000);
        assert_eq!(stale.len(), 1);
        assert!(
            hub.staleness
                .lock()
                .unwrap()
                .ensure_fresh_for_execution(&rel, 16_000_000_000)
                .is_err()
        );
        match rx.try_recv().unwrap() {
            WsEvent::System {
                channel: SystemChannel::Risk,
                payload,
                ..
            } => assert_eq!(payload["event"], "feed_stale"),
            other => panic!("expected feed_stale risk event, got {other:?}"),
        }
        // Second sweep does not spam.
        assert!(hub.sweep_stale(20_000_000_000).is_empty());

        // New tick restores freshness.
        hub.publish_tick(&tick, 21_000_000_000);
        assert!(
            hub.staleness
                .lock()
                .unwrap()
                .ensure_fresh_for_execution(&rel, 22_000_000_000)
                .is_ok()
        );
    }
}
