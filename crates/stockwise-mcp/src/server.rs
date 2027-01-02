//! 20-tool `rmcp` MCP server over stdio and loopback-only Streamable HTTP.
//!
//! All tools return deterministic market data, local `.swv` vault records,
//! historical backtest simulations, or paper-account operations. No live
//! order execution tool is exposed over MCP, and outputs are strictly
//! non-advisory educational data — never buy/sell recommendations or price
//! targets.

use crate::ToolError;
use crate::orders::{self, Notes, Order};
use crate::paper_run::RunComparer;
use crate::ranges::{self, Part};
use crate::real::RealShares;
use crate::sessions::{self, Calls, HttpSessions};
use crate::signals::SignalReader;
use crate::staged::Store;
use crate::strategy_text::Source;
use crate::streams::{Hub, Reads, StreamSettings, Subscription, Topic};
use crate::tested::Finished;
use crate::tool_error::{error_answer, plain, saying, whole};
use anyhow::{Context, Result};
use rmcp::model::{
    CallToolRequestMethod, CallToolRequestParams, CallToolResponse, CallToolResult, Implementation,
    JsonObject, ListResourceTemplatesResult, ListResourcesResult, ListToolsResult,
    PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse,
    ResourceUpdatedNotificationParam, ServerCapabilities, ServerConfig, SubscribeRequestParams,
    SubscriptionFilter, Tool, ToolAnnotations, UnsubscribeRequestParams,
};
use rmcp::service::{RequestContext, RoleServer, SubscriptionContext};
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, ServerHandler};
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use std::collections::{BTreeSet, HashMap};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;
use stockwise_bus::{Clock, WallClock};
use stockwise_engine::{
    Candidate, CostModel, DividendSet, FillModel, FillTiming, LossLimitEffect, MonteCarloSummary,
    PaperBackplane, PriceList, ReplayConfig, ReplayResult, StrategyKind, TestCommand, TestLog,
    TomlStrategySpec, WalkForwardReport,
    benchmark::{Assessment, assess, covers_window, is_crypto, market_index, total_return_index},
    cold_symbols, compare_candidates, lead_bars, loss_limit_effect, monte_carlo_bootstrap,
    period_count, run_cpcv_all, run_replay_after, run_walk_forward, split_warmup,
};
use stockwise_types::{
    Bar, Currency, ExecutionEvent, InstrumentId, MarketEvent, Money, OrderBookL2, Price, Qty,
    RiskLimits, Side, StartingCash,
};
use stockwise_vault::{SegmentKind, Vault};
use stockwise_venues::TimeFrame;
use stockwise_venues::frames::{self, Known};
use stockwise_venues::history;
use stockwise_venues::references::{Needed, name, no_prices_text};
use stockwise_venues::{
    KeylessRouter, MarketFeed, OsKeyring, SecretBackend, build_venue_catalog, is_real,
    quote_currency_known, venue_account_key,
};

/// Non-advisory educational disclaimer attached to analytical and execution outputs.
pub const DISCLAIMER: &str = "Deterministic market data, historical simulations, and paper-account \
operations for educational and research purposes only. Not financial advice, not a buy/sell \
recommendation, and not a SEBI-registered investment advisory or research analyst service. \
No price targets or forecasts.";

/// Canonical names of all 26 MCP tools exposed by [`StockWiseMcpServer`].
pub const TOOL_NAMES: &[&str] = &[
    "get_quote",
    "get_bars",
    "get_orderbook",
    "find_symbol",
    "list_venues",
    "vault_list",
    "vault_pull",
    "vault_verify",
    "vault_export",
    "list_strategies",
    "check_strategy",
    "run_backtest",
    "compare_paper_run",
    "check_signals",
    "get_saved_signals",
    "get_paper_positions",
    "get_paper_fills",
    "list_proposed_orders",
    "preview_order",
    "place_paper_order",
    "cancel_paper_order",
    "list_watchlists",
    "create_watchlist",
    "add_to_watchlist",
    "remove_from_watchlist",
    "delete_watchlist",
];

const OFFLINE: &str = "live keyless router is not enabled (offline mode)";

static ORDER_SEQ: AtomicU64 = AtomicU64::new(1);

/// Gives the risk limits as they are now, or why they cannot be read.
pub type RiskSource = Arc<dyn Fn() -> Result<RiskLimits, String> + Send + Sync>;

/// Runtime configuration shared across all MCP tool invocations.
#[derive(Clone)]
pub struct McpContext {
    /// Local `.swv` market-data vault directory.
    pub vault_dir: PathBuf,
    /// SQLite WAL database path for the paper-trading ledger.
    pub paper_db_path: PathBuf,
    /// Default settlement currency for paper execution and backtests.
    pub default_currency: Currency,
    /// What each currency of a new paper account, and a backtest, begins with.
    pub starting_cash: StartingCash,
    /// Whose charges paper orders and backtests pay.
    pub charges: PriceList,
    /// Risk limits at the start. The tools use [`Self::limits`].
    pub risk_limits: RiskLimits,
    /// Reads the limits again for each paper order and backtest (`None` keeps `risk_limits`).
    pub risk_source: Option<RiskSource>,
    /// Where finished backtests are noted for later ones to count (`None` notes and counts nothing).
    pub test_log: Option<TestLog>,
    /// `[risk] max_drawdown_pct`, for strategies without a stricter one of their own.
    pub max_drawdown_pct: Option<Decimal>,
    /// Whether short selling is permitted in backtest replays.
    pub allow_short: bool,
    /// Optional live keyless market-data router (`None` keeps execution strictly offline).
    pub router: Option<KeylessRouter>,
}

impl McpContext {
    /// The risk limits as they are now, or why they are not known.
    pub fn limits(&self) -> Result<RiskLimits, String> {
        self.risk_source
            .as_ref()
            .map_or(Ok(self.risk_limits), |read| read())
    }
}

/// `rmcp` [`ServerHandler`] exposing StockWise's 20 trading, vault, backtest, and paper-order tools.
#[derive(Clone)]
pub struct StockWiseMcpServer {
    ctx: Arc<McpContext>,
    hub: Arc<Hub>,
    session: Arc<Session>,
    compare_run: Option<RunComparer>,
    signals: Option<SignalReader>,
    /// Where orders for the Alpaca practice account wait; `None` unless the user turned that on.
    staged: Option<Store>,
    /// See [`Self::reading_only`].
    read_only: bool,
    /// See [`Self::showing_real_shares`].
    real: Option<RealShares>,
    /// See [`Self::in_account`].
    account: Option<String>,
    /// Where watchlists are read and written (`None` uses `watchlists.json` beside `paper_db_path`).
    watchlists: Option<crate::watchlists::WatchlistStore>,
}

/// The tools that work on the paper account.
const PAPER_TOOLS: [&str; 7] = [
    "compare_paper_run",
    "get_paper_positions",
    "get_paper_fills",
    "list_proposed_orders",
    "preview_order",
    "place_paper_order",
    "cancel_paper_order",
];

/// The subscriptions of one connection, by URI. They end with it.
#[derive(Default)]
struct Session {
    following: Mutex<HashMap<String, tokio::task::JoinHandle<()>>>,
    reads: Reads,
    /// Subscriptions that a newer app was promised, until [`ServerHandler::listen`] takes them.
    promised: Mutex<Vec<(String, Subscription)>>,
    /// Over HTTP, all sessions of the server, to end this one.
    http: Option<Arc<HttpSessions>>,
    calls: Arc<Calls>,
    /// Asks the app for a sign of life while it follows something.
    asking: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Drop for Session {
    fn drop(&mut self) {
        let following = self.following.get_mut();
        for task in following.unwrap_or_else(PoisonError::into_inner).values() {
            task.abort();
        }
        let asking = self.asking.get_mut();
        if let Some(task) = asking.unwrap_or_else(PoisonError::into_inner) {
            task.abort();
        }
    }
}

impl StockWiseMcpServer {
    /// Construct a new MCP server handler from `ctx`.
    #[must_use]
    pub fn new(ctx: McpContext) -> Self {
        Self::from_arc(Arc::new(ctx))
    }

    /// Construct a new MCP server handler sharing an existing `Arc<McpContext>`.
    #[must_use]
    pub fn from_arc(ctx: Arc<McpContext>) -> Self {
        let hub = Arc::new(Hub::new(Arc::clone(&ctx), StreamSettings::default()));
        Self {
            ctx,
            hub,
            session: Arc::default(),
            compare_run: None,
            signals: None,
            staged: None,
            read_only: false,
            real: None,
            account: None,
            watchlists: None,
        }
    }

    /// Point the watchlist tools at `store` (with the settings file's `[[groups]]`).
    #[must_use]
    pub fn with_watchlists(mut self, store: crate::watchlists::WatchlistStore) -> Self {
        self.watchlists = Some(store);
        self
    }

    fn watchlist_store(&self) -> crate::watchlists::WatchlistStore {
        self.watchlists
            .clone()
            .unwrap_or_else(|| crate::watchlists::WatchlistStore::beside(&self.ctx.paper_db_path))
    }

    /// The person who started the server has several paper accounts, and chose this one. The app hears its name with
    /// each answer about it, and cannot ask for another.
    #[must_use]
    pub fn in_account(mut self, name: Option<String>) -> Self {
        self.account = name;
        self
    }

    /// Say in `answer` which paper account it is about.
    fn name_account(&self, answer: &mut Value) {
        if let (Some(account), Value::Object(map)) = (&self.account, answer) {
            map.insert("account".to_string(), json!(account));
        }
    }

    /// Let `compare_paper_run` work, with `compare`.
    #[must_use]
    pub fn comparing_runs(mut self, compare: RunComparer) -> Self {
        self.compare_run = Some(compare);
        self
    }

    /// Let `check_signals` and `get_saved_signals` work, with `read`.
    #[must_use]
    pub fn reading_signals(mut self, read: SignalReader) -> Self {
        self.signals = Some(read);
        self
    }

    /// Offer the tools that prepare an order for the Alpaca practice account, which a person has to
    /// send. Only for a connection that no
    /// other user or program can use.
    #[must_use]
    pub fn staging(mut self) -> Self {
        self.staged = Some(Store::beside(&self.ctx.paper_db_path));
        self
    }

    /// Offer the tools that read the user's real shares. Only when the user has switched them on, and only for
    /// a connection that no other user or program can use.
    #[must_use]
    pub fn showing_real_shares(mut self, real: RealShares) -> Self {
        self.real = Some(real);
        self
    }

    /// The user's real shares, while this connection may read them.
    fn real(&self) -> Option<&RealShares> {
        self.real.as_ref().filter(|real| (real.allowed)())
    }

    /// Offer no tool that changes the paper account or prepares an order, also not those of
    /// [`Self::staging`]. Price history can still be downloaded, because a backtest needs it. It is about what an
    /// app can change: what [`Self::showing_real_shares`] offers only reads, so it stays.
    #[must_use]
    pub fn reading_only(mut self) -> Self {
        self.read_only = true;
        self
    }

    fn tools(&self) -> Vec<Tool> {
        let mut tools = if self.read_only {
            crate::read_only::tools()
        } else {
            all_tools()
        };
        if self.staged.is_some() && !self.read_only {
            tools.extend(crate::staged::tools());
        }
        if self.real().is_some() {
            tools.extend(crate::real::tools());
        }
        tools
    }

    /// Feed the live resources with `settings`.
    #[must_use]
    pub fn streaming(mut self, settings: StreamSettings) -> Self {
        self.hub = Arc::new(Hub::new(Arc::clone(&self.ctx), settings));
        self
    }

    /// The same server for another HTTP connection: shared feeds, its own subscriptions. Every
    /// program on this computer can connect, so it never offers the tools of [`Self::staging`] or
    /// [`Self::showing_real_shares`].
    fn for_new_connection(&self, http: Arc<HttpSessions>) -> Self {
        let mut session = Session::default();
        session.http = Some(http);
        Self {
            session: Arc::new(session),
            staged: None,
            real: None,
            ..self.clone()
        }
    }

    /// Send this connection an update whenever `uri` changes.
    fn follow(&self, uri: String, context: &RequestContext<RoleServer>) -> Result<(), ErrorData> {
        let topic = self.topic(&uri)?;
        let following = &self.session.following;
        let mut following = following.lock().unwrap_or_else(PoisonError::into_inner);
        if following.get(&uri).is_some_and(|task| !task.is_finished()) {
            self.keep_open(context);
            return Ok(());
        }
        let subscription = self.hub.subscribe(topic);
        let subscription = subscription.map_err(|e| ErrorData::invalid_params(e, None))?;
        self.keep_open(context);
        let (name, peer) = (uri.clone(), context.peer.clone());
        let send = move || {
            let update = ResourceUpdatedNotificationParam::new(name.clone());
            let peer = peer.clone();
            async move {
                // Over HTTP an app can be between two streams, which is no reason to stop.
                let _ = peer.notify_resource_updated(update).await;
                !peer.is_transport_closed()
            }
        };
        let reads = (Arc::clone(&self.session.reads), uri.clone());
        let task = tokio::spawn(subscription.forward(Some(reads), send));
        following.insert(uri, task);
        Ok(())
    }

    fn promised(&self) -> MutexGuard<'_, Vec<(String, Subscription)>> {
        let promised = &self.session.promised;
        promised.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keep the HTTP session of this connection open while the app is there.
    fn keep_open(&self, context: &RequestContext<RoleServer>) {
        let Some(http) = &self.session.http else {
            return;
        };
        let Some(id) = sessions::session_id(context.extensions.get()) else {
            return;
        };
        let asking = &self.session.asking;
        let mut asking = asking.lock().unwrap_or_else(PoisonError::into_inner);
        if asking.as_ref().is_none_or(|task| task.is_finished()) {
            let calls = Arc::clone(&self.session.calls);
            let watch = Arc::clone(http).watch(id, context.peer.clone(), calls);
            *asking = Some(tokio::spawn(watch));
        }
    }

    fn topic(&self, uri: &str) -> Result<Topic, ErrorData> {
        match crate::streams::parse(uri, &self.hub.settings.watch) {
            Some(topic) => topic.map_err(|e| ErrorData::invalid_params(e, None)),
            None if crate::resources::known(uri) => Err(ErrorData::invalid_params(
                format!("`{uri}` sends no updates; read it when you need it"),
                None,
            )),
            None => Err(crate::resources::unknown(uri)),
        }
    }

    /// Execute a tool directly by name and JSON argument map (used by `call_tool` and tests).
    pub async fn dispatch_tool(
        &self,
        name: &str,
        args: &Map<String, Value>,
    ) -> Result<Value, DispatchError> {
        // First, so that no code of a tool that is not offered runs.
        if self.read_only
            && let Some(refused) = crate::read_only::refusal(name)
        {
            return Err(DispatchError::Tool(refused));
        }
        crate::arguments::check(&self.tools(), name, args).map_err(DispatchError::Tool)?;
        if self.read_only && name == "get_paper_positions" {
            let mut answer = crate::read_only::positions(&self.ctx).map_err(DispatchError::Tool)?;
            self.name_account(&mut answer);
            return Ok(answer);
        }
        if let Some(store) = &self.staged
            && crate::staged::TOOL_NAMES.contains(&name)
        {
            let answer = crate::staged::call(&self.ctx, store, name, args).await;
            return match answer {
                Ok(value) => Ok(value),
                Err(why) => Err(DispatchError::Tool(
                    crate::symbols::enrich_error(&self.ctx, name, args, why).await,
                )),
            };
        }
        if let Some(real) = self.real()
            && crate::real::TOOL_NAMES.contains(&name)
        {
            let answer = crate::real::call(real, name, args).await;
            return answer.map_err(DispatchError::Tool);
        }
        let mut answer = self.run_tool(name, args).await;
        if let Err(DispatchError::Tool(why)) = answer {
            answer = Err(DispatchError::Tool(
                crate::symbols::enrich_error(&self.ctx, name, args, why).await,
            ));
        }
        if let Some(what) = orders::take_format_change(&self.ctx) {
            match &mut answer {
                Ok(Value::Object(map)) => {
                    let notes = map.entry("notes").or_insert_with(|| json!([]));
                    if let Some(notes) = notes.as_array_mut() {
                        notes.insert(0, what.into());
                    }
                }
                Err(DispatchError::Tool(why)) => why.message.push_str(&format!("; {what}")),
                _ => {}
            }
        }
        if let Ok(answer) = &mut answer
            && PAPER_TOOLS.contains(&name)
        {
            self.name_account(answer);
        }
        answer
    }

    async fn run_tool(
        &self,
        name: &str,
        args: &Map<String, Value>,
    ) -> Result<Value, DispatchError> {
        match name {
            "get_quote" => tool_get_quote(&self.ctx, args)
                .await
                .map_err(DispatchError::Tool),
            "get_bars" => tool_get_bars(&self.ctx, args)
                .await
                .map_err(DispatchError::Tool),
            "get_orderbook" => tool_get_orderbook(&self.ctx, args)
                .await
                .map_err(DispatchError::Tool),
            "find_symbol" => crate::symbols::tool_find_symbol(&self.ctx, args)
                .await
                .map_err(DispatchError::Tool),
            "list_venues" => Ok(list_venues_with_backend(&OsKeyring)),
            "vault_list" => tool_vault_list(&self.ctx, args).map_err(DispatchError::Tool),
            "vault_pull" => tool_vault_pull(&self.ctx, args)
                .await
                .map_err(DispatchError::Tool),
            "vault_verify" => tool_vault_verify(&self.ctx, args).map_err(DispatchError::Tool),
            "vault_export" => tool_vault_export(&self.ctx, args).map_err(DispatchError::Tool),
            "list_strategies" => Ok(tool_list_strategies()),
            "check_strategy" => {
                crate::strategy_text::check_strategy(args).map_err(DispatchError::Tool)
            }
            "run_backtest" => tool_run_backtest(&self.ctx, args)
                .await
                .map_err(DispatchError::Tool),
            "compare_paper_run" => crate::paper_run::compare(self.compare_run.as_ref(), args)
                .await
                .map_err(DispatchError::Tool),
            "check_signals" => crate::signals::check(self.signals.as_ref(), args, self.read_only)
                .await
                .map_err(DispatchError::Tool),
            "get_saved_signals" => crate::signals::saved(self.signals.as_ref(), args)
                .await
                .map_err(DispatchError::Tool),
            "get_paper_positions" => tool_settled_positions(&self.ctx)
                .await
                .map_err(DispatchError::Tool),
            "get_paper_fills" => tool_get_paper_fills(&self.ctx, args).map_err(DispatchError::Tool),
            "list_proposed_orders" => {
                tool_list_proposed_orders(&self.ctx, args).map_err(DispatchError::Tool)
            }
            "preview_order" => tool_preview_order(&self.ctx, args)
                .await
                .map_err(DispatchError::Tool),
            "place_paper_order" => tool_place_paper_order(&self.ctx, args)
                .await
                .map_err(DispatchError::Tool),
            "cancel_paper_order" => tool_cancel_paper_order(&self.ctx, args)
                .await
                .map_err(DispatchError::Tool),
            name if crate::watchlists::TOOL_NAMES.contains(&name) => {
                crate::watchlists::call(&self.ctx, &self.watchlist_store(), name, args)
                    .await
                    .map_err(DispatchError::Tool)
            }
            _ => Err(DispatchError::UnknownTool),
        }
    }
}

/// Internal distinction between protocol-level unknown tools and caller-visible tool errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchError {
    /// Tool name is not registered on this server (maps to JSON-RPC `-32601`).
    UnknownTool,
    /// Tool ran (or validated inputs) and returned a caller-visible error message.
    Tool(ToolError),
}

// `subscribe` and `unsubscribe` are what apps before the 2026-07-28 protocol use.
#[allow(deprecated)]
impl ServerHandler for StockWiseMcpServer {
    fn get_info(&self) -> ServerConfig {
        let broker = if self.read_only {
            "The user connected this app for reading only: no tool places, prepares or cancels an order, \
             and none changes the paper account. Do not do it another way, such as with `stockwise order` \
             in a terminal."
        } else if self.staged.is_some() {
            "You can prepare an order for the user's Alpaca practice account (no real money) with \
             stage_practice_order, but only the user can send it, in their own terminal. Never run \
             `stockwise order confirm` or type its code yourself."
        } else {
            "No tool sends an order to a broker."
        };
        let real = if self.real().is_some() {
            " The user allows you to read their real shares with the get_real_ tools. Use them only when the \
             user asks about those, and never advise on them."
        } else {
            ""
        };
        let account = self.account.as_ref().map(|name| {
            format!(
                " The user has several paper accounts and gave you the one named `{name}`. You cannot see or use the \
                 others, and results of several accounts must not be added together."
            )
        });
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .enable_resources_subscribe()
                .build(),
        )
        .with_server_info(Implementation::new("stockwise", env!("CARGO_PKG_VERSION")))
        .with_instructions(format!(
            "StockWise local algorithmic trading MCP server. All outputs are deterministic \
                 market data, historical backtest simulations, or paper-account operations for \
                 educational and research use only — never buy/sell recommendations or price \
                 targets. {broker}{real}{}",
            account.unwrap_or_default()
        ))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tools().into_iter().find(|t| t.name.as_ref() == name)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(self.tools()))
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        Ok(ListResourcesResult::with_all_items(crate::resources::list()))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        let followed = {
            let following = &self.session.following;
            let following = following.lock().unwrap_or_else(PoisonError::into_inner);
            following.contains_key(&request.uri)
        };
        // The app is back after its unread updates had stopped, and expects the next ones. When
        // there is no room any more it still gets what it asked for.
        if followed {
            let _ = self.follow(request.uri.clone(), &context);
        }
        let answer = match crate::streams::parse(&request.uri, &self.hub.settings.watch) {
            Some(topic) => {
                let topic = topic.map_err(|e| ErrorData::invalid_params(e, None))?;
                let mut value = self.hub.read(&topic).await;
                if [crate::streams::RISK_URI, crate::streams::RUNS_URI].contains(&&*request.uri) {
                    self.name_account(&mut value);
                }
                crate::resources::contents(&request.uri, &value)
            }
            None => {
                let mut value = crate::resources::read(&self.ctx, &request.uri)?;
                self.name_account(&mut value);
                crate::resources::contents(&request.uri, &value)
            }
        };
        // Asked again: the app may have unsubscribed meanwhile, and then nothing would remove it.
        let following = &self.session.following;
        let following = following.lock().unwrap_or_else(PoisonError::into_inner);
        if following.contains_key(&request.uri) {
            let reads = &self.session.reads;
            reads
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(request.uri, Instant::now());
        }
        Ok(answer.into())
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, ErrorData> {
        Ok(ListResourceTemplatesResult::with_all_items(
            crate::resources::templates(),
        ))
    }

    async fn subscribe(
        &self,
        request: SubscribeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<(), ErrorData> {
        self.follow(request.uri, &context)
    }

    async fn unsubscribe(
        &self,
        request: UnsubscribeRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), ErrorData> {
        let following = &self.session.following;
        let mut following = following.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(task) = following.remove(&request.uri) {
            task.abort();
        }
        if following.is_empty() {
            let asking = &self.session.asking;
            let mut asking = asking.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(task) = asking.take() {
                task.abort();
            }
        }
        let reads = &self.session.reads;
        reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&request.uri);
        Ok(())
    }

    /// Newer apps ask for updates with `subscriptions/listen`. What is left out of the answer is not
    /// followed; reading that resource says why. The answer goes out before [`Self::listen`] is called,
    /// so the places are taken here: another app could fill them in between.
    fn accepted_subscription_filter(
        &self,
        requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        let mut accepted = Vec::new();
        for uri in requested.resource_subscriptions.iter().flatten() {
            if accepted.iter().all(|(known, _)| known != uri)
                && let Ok(topic) = self.topic(uri)
                && let Ok(subscription) = self.hub.subscribe(topic)
            {
                accepted.push((uri.clone(), subscription));
            }
        }
        let filter = SubscriptionFilter::builder()
            .resource_subscriptions(accepted.iter().map(|(uri, _)| uri.as_str()))
            .build();
        self.promised().append(&mut accepted);
        Some(filter)
    }

    async fn listen(&self, context: SubscriptionContext) -> Result<(), ErrorData> {
        let mut tasks = tokio::task::JoinSet::new();
        let uris = context.accepted().resource_subscriptions.clone();
        let uris: BTreeSet<String> = uris.into_iter().flatten().collect();
        for uri in uris {
            let promised = {
                let mut promised = self.promised();
                let place = promised.iter().position(|(known, _)| *known == uri);
                place.map(|n| promised.swap_remove(n).1)
            };
            let subscription = promised.ok_or_else(|| {
                ErrorData::internal_error(format!("`{uri}` was not set aside"), None)
            })?;
            let sink = context.sink().clone();
            let send = move || {
                let (sink, uri) = (sink.clone(), uri.clone());
                async move { sink.notify_resource_updated(uri).await.is_ok() }
            };
            tasks.spawn(subscription.forward(None, send));
        }
        context.cancelled().await;
        Ok(())
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let empty = Map::new();
        let args = request.arguments.as_ref().unwrap_or(&empty);
        let _running = self.session.calls.begin();
        match self.dispatch_tool(request.name.as_ref(), args).await {
            Ok(value) => Ok(CallToolResult::structured(value).into()),
            Err(DispatchError::UnknownTool) => {
                Err(ErrorData::method_not_found::<CallToolRequestMethod>())
            }
            Err(DispatchError::Tool(why)) => {
                Ok(CallToolResult::structured_error(error_answer(why.code, &why.message)).into())
            }
        }
    }
}

/// Serve the 20-tool StockWise MCP server over stdin/stdout.
pub async fn serve_stdio(server: StockWiseMcpServer) -> Result<()> {
    let running = rmcp::serve_server(server, rmcp::transport::io::stdio())
        .await
        .map_err(|e| anyhow::anyhow!("MCP stdio initialization failed: {e}"))?;
    running
        .waiting()
        .await
        .map_err(|e| anyhow::anyhow!("MCP stdio session terminated with error: {e}"))?;
    Ok(())
}

/// Serve the 20-tool StockWise MCP server over Streamable HTTP bound strictly to `127.0.0.1:{port}`.
pub async fn serve_http(server: StockWiseMcpServer, port: u16) -> Result<()> {
    let config = StreamableHttpServerConfig::default().with_allowed_hosts([
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
        format!("localhost:{port}"),
        format!("127.0.0.1:{port}"),
        format!("[::1]:{port}"),
    ]);
    let http = HttpSessions::new(server.hub.settings.idle);
    let (all, listener) = (Arc::clone(&http.all), Arc::clone(&http));
    let mcp_service = StreamableHttpService::new(
        move || Ok(server.for_new_connection(Arc::clone(&http))),
        all,
        config,
    );
    let listen = axum::middleware::from_fn_with_state(listener, HttpSessions::listen);
    let app = axum::Router::new()
        .nest_service("/mcp", mcp_service)
        .layer(listen);
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("failed to bind MCP HTTP server on {addr}"))?;
    axum::serve(listener, app)
        .await
        .context("MCP HTTP server terminated with error")?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Tool definitions & JSON Schemas (constructed without external schemars dep)
// ---------------------------------------------------------------------------

pub(crate) fn schema_obj(properties: Value, required: &[&str]) -> Arc<JsonObject> {
    let mut map = Map::new();
    map.insert("type".into(), json!("object"));
    map.insert("properties".into(), properties);
    if !required.is_empty() {
        map.insert("required".into(), json!(required));
    }
    map.insert("additionalProperties".into(), json!(false));
    Arc::new(map)
}

fn annotations(
    read_only: bool,
    destructive: bool,
    idempotent: bool,
    open_world: bool,
) -> ToolAnnotations {
    ToolAnnotations::new()
        .read_only(read_only)
        .destructive(destructive)
        .idempotent(idempotent)
        .open_world(open_world)
}

pub(crate) fn read_only_local() -> ToolAnnotations {
    annotations(true, false, true, false)
}

pub(crate) fn read_only_remote() -> ToolAnnotations {
    annotations(true, false, true, true)
}

/// Build the complete list of all 25 MCP [`Tool`] definitions.
#[must_use]
pub fn all_tools() -> Vec<Tool> {
    let mut tools = vec![
        Tool::new(
            "get_quote",
            "Only reads: fetches the last price and, where the source has them, the best bid, best ask and spread, also of coins. Say the price with its `currency` (a London share quoted in pence is already in pounds) and, when `market_open` is not true, with its `price_time`. Market data only, not financial advice.",
            schema_obj(
                json!({
                    "symbol": { "type": "string", "description": "Instrument identifier (e.g. AAPL, BTCUSDT, BINANCE:BTCUSDT, RELIANCE.NS)." }
                }),
                &["symbol"],
            ),
        )
        .with_annotations(read_only_remote()),
        Tool::new(
            "get_bars",
            "Only reads: returns OHLCV prices, saved or from the live feed. Without dates: the newest bars. For certain days give `from` and `to`; for a long period add `summary`, which gives the first and last close, the highest and the lowest price instead of rows. `cut` says what is left out and how to get it. If `note` is set, say it. Informational data only.",
            schema_obj(
                json!({
                    "symbol": { "type": "string", "description": "Instrument identifier." },
                    "resolution": { "type": "string", "description": "Bar resolution (e.g. 1m, 5m, 15m, 1h, 1d). Default: 1d." },
                    "from": { "type": "string", "description": "First day, YYYY-MM-DD." },
                    "to": { "type": "string", "description": "Last day, YYYY-MM-DD. Default: today." },
                    "summary": { "type": "boolean", "description": "One summary of the period instead of its bars. Needs `from`. Default: false." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 5000, "description": "Most bars in the answer. More than 200 can be too long for a chat. Default: 100." },
                    "skip": { "type": "integer", "minimum": 0, "description": "For the next part of a cut answer: the number that `cut` names. Needs `from`." }
                }),
                &["symbol"],
            ),
        )
        .with_annotations(read_only_remote()),
        Tool::new(
            "get_orderbook",
            "Only reads: fetches the live order book of a coin: how much is on offer at each price level. For the price or the bid/ask spread alone use get_quote. Informational market data only.",
            schema_obj(
                json!({
                    "symbol": { "type": "string", "description": "Instrument identifier." },
                    "depth": { "type": "integer", "minimum": 1, "maximum": 100, "description": "Price levels per side. Default: 10." }
                }),
                &["symbol"],
            ),
        )
        .with_annotations(read_only_remote()),
        crate::symbols::tool_def(),
        Tool::new(
            "list_venues",
            format!(
                "Only reads: lists all {} supported venues and whether credentials are in the OS keyring. Never exposes secret values.",
                build_venue_catalog().len()
            ),
            schema_obj(json!({}), &[]),
        )
        .with_annotations(read_only_local()),
        Tool::new(
            "vault_list",
            "Only reads: lists the .swv segments stored in the local market-data vault, with the number of records (`record_count`) and the dates of each. For how much is saved use this, not vault_export.",
            schema_obj(
                json!({
                    "symbol": { "type": "string", "description": "Optional instrument filter." }
                }),
                &[],
            ),
        )
        .with_annotations(read_only_local()),
        Tool::new(
            "vault_pull",
            "Changes local data: downloads finished bars for a date range into the local vault, filling only what is missing. A series whose prices changed at the venue (a split) is replaced.",
            schema_obj(
                json!({
                    "symbol": { "type": "string", "description": "Instrument identifier." },
                    "resolution": { "type": "string", "description": "Bar resolution: 1m or 1d. Default: 1d." },
                    "from": { "type": "string", "description": "First day, YYYY-MM-DD. Default: what is already saved, else 5 years (1d) or 7 days (1m)." },
                    "to": { "type": "string", "description": "Last day, YYYY-MM-DD. Default: today." }
                }),
                &["symbol"],
            ),
        )
        .with_annotations(annotations(false, true, true, true)),
        Tool::new(
            "vault_verify",
            "Only reads: checks path safety, length, decimal scale and CRC32 of local .swv segments.",
            schema_obj(
                json!({
                    "symbol": { "type": "string", "description": "Optional instrument filter." }
                }),
                &[],
            ),
        )
        .with_annotations(read_only_local()),
        Tool::new(
            "vault_export",
            "Only reads: returns records saved in the local vault as JSON or CSV, oldest first, for certain days with `from` and `to`. Use it for CSV and for recorded prices (`ticks`), and get_bars for all other questions about prices. `cut` says what is left out and how to get it.",
            schema_obj(
                json!({
                    "symbol": { "type": "string", "description": "Instrument identifier." },
                    "kind": { "type": "string", "enum": ["bars_1d", "bars_1m", "ticks"], "description": "Segment kind. Default: bars_1d." },
                    "format": { "type": "string", "enum": ["json", "csv"], "description": "Export format. Default: json." },
                    "from": { "type": "string", "description": "First day, YYYY-MM-DD. Default: the first saved one." },
                    "to": { "type": "string", "description": "Last day, YYYY-MM-DD. Default: the last saved one." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 5000, "description": "Most records in the answer. More than 200 can be too long for a chat. Default: 200." },
                    "skip": { "type": "integer", "minimum": 0, "description": "For the next part of a cut answer: the number that `cut` names." }
                }),
                &["symbol"],
            ),
        )
        .with_annotations(read_only_local()),
        Tool::new(
            "list_strategies",
            "Only reads: lists the built-in strategies (sma-cross, rsi-reversion, breakout) and the TOML v2 strategy schema, with rules, baskets, position sizes and stops.",
            schema_obj(json!({}), &[]),
        )
        .with_annotations(read_only_local()),
        Tool::new(
            "check_strategy",
            "Only reads: checks the text of a strategy file that you wrote and says in plain words what the rule does: when it buys and sells, size and stops. Downloads and saves nothing. An error names the line to correct. Use it before run_backtest when the user describes a rule of their own.",
            schema_obj(
                json!({
                    "strategy": { "type": "string", "description": "The text of a TOML v2 strategy file, each setting on its own line, at most 16384 bytes; see list_strategies. Not a name or a path." }
                }),
                &["strategy"],
            ),
        )
        .with_annotations(read_only_local()),
        Tool::new(
            "run_backtest",
            "Changes local data: first downloads missing or stale bars into the local vault, then replays a strategy over them, for one `symbol` or for several `symbols` in one account, and notes the test in the user's list of tests. To compare strategies, give all in one call with `compare_with`, not one call each: only then do the checks for luck count every try. Orders fill at the next bar's open. Large orders cost more and take at most `max_volume` of a bar's volume; `volume` in the result lists the orders that got less than they wanted. Dividends are paid as cash on the ex-date to the shares held, before tax and not reinvested; `dividends` in the result says how much of the return they are, or that none were available. Compares with buy and hold and the market index (^SP500TR, which counts dividends, else ^GSPC or ^NSEI, which do not; see `index.includes_dividends`) and says why orders were refused or never placed. Historical samples only, not forecasts or advice.",
            schema_obj(
                json!({
                    "strategy": { "type": "string", "description": "Built-in strategy (sma-cross, rsi-reversion, breakout), the path of a .toml strategy file, or the text of one, each setting on its own line; see list_strategies. A text is not saved as a file. In `compare_with`, put a line with --- before and after the text of a strategy. A rebalance basket needs `symbols`." },
                    "symbol": { "type": "string", "description": "Instrument identifier. Give either `symbol` or `symbols`." },
                    "symbols": { "type": "string", "description": "Several instrument identifiers, separated by commas, such as AAPL,MSFT,JNJ,JPM. They share one account and must trade in one currency. An equal-weight basket needs enough of them to keep each below max_position_weight_pct (25% by default)." },
                    "compare_with": { "type": "string", "description": "More strategies to test on the same bars, cash and costs, separated by commas, such as breakout,rsi-reversion. The answer then has one report for each under `strategies`, and `highest_sharpe` says how far luck explains the best of them." },
                    "initial_cash": { "type": "string", "description": "Exact decimal starting cash, for each strategy. Default: the amount in the user's settings, else 100000." },
                    "qty": { "type": "string", "description": "Exact decimal per-trade quantity of a built-in strategy. Default: 1." },
                    "size": { "type": "string", "description": "Size of each buy: a share of the account such as 20%, or a quantity such as 10. Replaces the size in a strategy file. Not with `qty`, and not for a rebalance basket." },
                    "resolution": { "type": "string", "enum": ["bars_1d", "bars_1m", "1d", "1m", "5m", "15m", "30m", "1h", "1w"], "description": "Bar size. 5m to 1h reach back about a month only. Default: bars_1d." },
                    "from": { "type": "string", "description": "First day, YYYY-MM-DD. Default: what is already saved, else 5 years (1d) or 7 days (1m)." },
                    "to": { "type": "string", "description": "Last day, YYYY-MM-DD. Default: today." },
                    "walkforward": { "type": "boolean", "description": "Include walk-forward split validation report. Default: false." },
                    "dividends": { "type": "string", "enum": ["on", "off"], "description": "Count dividends of shares. Off gives the price return alone. Default: on." },
                    "slippage": { "type": "string", "enum": ["square-root", "fixed"], "description": "square-root costs more for larger orders and limits them to max_volume. fixed costs the same for any size and fills every order whole. Default: square-root." },
                    "max_volume": { "type": "string", "description": "Largest share of a bar's volume that orders may fill, such as 5%. Not with fixed slippage. Default: 10%." },
                    "price_limits": { "type": "string", "enum": ["on", "off"], "description": "Leave orders unfilled on days when an Indian share was locked at its price limit. Default: on." },
                    "cpcv": { "type": "boolean", "description": "Cross-validate nearby parameter sets (CPCV) and report the probability of overfitting and deflated Sharpe. Needs a long history; use an earlier `from`. Default: false." },
                    "monte_carlo": { "type": "integer", "minimum": 1, "maximum": 10000, "description": "Optional deterministic bootstrap Monte Carlo iteration count." }
                }),
                &["strategy"],
            ),
        )
        .with_annotations(annotations(false, true, true, true)),
        Tool::new(
            "compare_paper_run",
            "Changes local data: first downloads missing or stale bars into the local vault, then compares a strategy that `stockwise run` has traded on paper with a backtest over the same days, symbols and settings. Shows both results and the trades that only one of them made, with the reason where it is known. The paper account is only read. Say `too_few_trades` and `notes` with the numbers. For several strategies against each other use `run_backtest` with `compare_with`. Paper trading only, not forecasts or advice.",
            schema_obj(
                json!({
                    "strategy": { "type": "string", "description": "The strategy as given to `stockwise run`: a built-in name (sma-cross, rsi-reversion, breakout), the path of a .toml strategy file, or the name in that file." },
                    "symbols": { "type": "string", "description": "The symbols that `run` traded, separated by commas. Needed only when it traded the strategy with several lists: without it the last settings count." },
                    "resolution": { "type": "string", "enum": ["1d", "1m", "5m", "15m", "30m", "1h", "1w"], "description": "The bar size of `run`. Default: that of its last start." },
                    "size": { "type": "string", "description": "The --size given to `run`, such as 20%. Default: that of its last start." },
                    "from": { "type": "string", "description": "Leave out starts of `run` before this day, YYYY-MM-DD." }
                }),
                &["strategy"],
            ),
        )
        .with_annotations(annotations(false, true, true, true)),
        Tool::new(
            "check_signals",
            "Changes local data: downloads daily prices, then says what a rule that the user chose says about each share after its last finished day: `enter`, `hold`, `exit`, `out` or `no_answer` with the reason, and how the rule did on that share. Use it for questions such as \"what does my rule say today?\". The answers are saved in the user's signal log, once for each day, and nobody can delete them: set `save` to false when you only try something out. The output of a rule, not advice: never turn it into \"buy\" or \"sell\", and never rank shares by it.",
            schema_obj(
                json!({
                    "strategy": { "type": "string", "description": "The user's rule: a built-in name (sma-cross, rsi-reversion, breakout) or the path of a .toml strategy file. If the user did not name one, ask." },
                    "symbols": { "type": "string", "description": "Shares, separated by commas, such as AAPL,INFY.NS, at most 50. Give either `symbols` or `group`." },
                    "group": { "type": "string", "description": "The name of a group of shares in the user's settings file." },
                    "save": { "type": "boolean", "description": "Save the answers in the signal log. Default: true." }
                }),
                &["strategy"],
            ),
        )
        .with_annotations(annotations(false, false, true, true)),
        Tool::new(
            "get_saved_signals",
            "Changes local data: downloads prices, but only with `score`. Returns the signals that the user has saved, newest first, or with `score` how they turned out after 20 trading days. It never changes or deletes a signal. Say `verdict_text` with a score. The output of rules that the user chose, not advice.",
            schema_obj(
                json!({
                    "score": { "type": "boolean", "description": "How the signals turned out, in place of the list. Default: false." },
                    "strategy": { "type": "string", "description": "Only this rule with the settings it has now: a built-in name or the path of a .toml strategy file. Default: all rules." },
                    "symbols": { "type": "string", "description": "Only these shares, separated by commas. Not with `score`." },
                    "all": { "type": "boolean", "description": "Also signals that said HOLD or OUT, not only ENTER and EXIT. Not with `score`. Default: false." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 5000, "description": "Most signals in the answer. Default: 100." },
                    "skip": { "type": "integer", "minimum": 0, "description": "For the next part of a cut answer: the number that `cut` names." }
                }),
                &[],
            ),
        )
        .with_annotations(annotations(false, false, true, true)),
        Tool::new(
            "get_paper_positions",
            "Changes local data: first corrects all holdings and waiting PAPER orders for new share splits, and fills or ends waiting orders against current prices, then returns cash, positions and the orders still waiting.",
            schema_obj(json!({}), &[]),
        )
        .with_annotations(annotations(false, false, true, true)),
        Tool::new(
            "get_paper_fills",
            "Only reads: returns saved fills from the paper ledger, optionally for one order_id. Waiting orders are checked by get_paper_positions, not here.",
            schema_obj(
                json!({
                    "order_id": { "type": "string", "description": "Optional exact client_order_id filter." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500, "description": "Maximum fills to return. Default: 50." }
                }),
                &[],
            ),
        )
        .with_annotations(read_only_local()),
        Tool::new(
            "list_proposed_orders",
            "Only reads: lists order proposals staged by `stockwise run --propose` with their estimated broker charges, break-even price, and risk-gate verdict. AI apps cannot approve, reject, or confirm proposals; human confirmation is terminal-only.",
            schema_obj(
                json!({
                    "status": {
                        "type": "string",
                        "enum": ["pending", "approving", "approved", "rejected", "expired"],
                        "description": "Optional status filter."
                    }
                }),
                &[],
            ),
        )
        .with_annotations(read_only_local()),
        Tool::new(
            "preview_order",
            "Only reads: runs the order on a throw-away copy of the paper ledger and reports the verdict place_paper_order would give. Nothing is saved.",
            schema_obj(
                json!({
                    "side": { "type": "string", "enum": ["buy", "sell"], "description": "Order side." },
                    "symbol": { "type": "string", "description": "Instrument identifier." },
                    "qty": { "type": "string", "description": "Exact positive decimal order quantity, as the user said it. If they did not say how many, ask them first and never choose a number yourself." },
                    "limit": { "type": "string", "description": "Optional exact positive decimal limit price, in the currency of the quote (pounds, not pence)." },
                    "intraday": { "type": "boolean", "description": "Use intraday instead of delivery charges. Indian symbols only, and only for orders that fill at once. Default: false." }
                }),
                &["side", "symbol", "qty"],
            ),
        )
        .with_annotations(read_only_remote()),
        Tool::new(
            "place_paper_order",
            "Places a PAPER order in the local ledger after the risk checks. It needs a current quote; a limit order the market has not reached waits: `Accepted` in `event` means that it is open and not filled yet, so say so. It first corrects the ledger for new share splits; after one in this share the order is refused once, with the quantity held now. NEVER places a live broker order.",
            schema_obj(
                json!({
                    "side": { "type": "string", "enum": ["buy", "sell"], "description": "Order side." },
                    "symbol": { "type": "string", "description": "Instrument identifier." },
                    "qty": { "type": "string", "description": "Exact positive decimal order quantity, as the user said it. If they did not say how many, ask them first and never choose a number yourself." },
                    "limit": { "type": "string", "description": "Optional exact positive decimal limit price, in the currency of the quote (pounds, not pence); a resting order if not marketable." },
                    "client_order_id": { "type": "string", "description": "Optional unique client order identifier." },
                    "intraday": { "type": "boolean", "description": "Use intraday instead of delivery charges. Indian symbols only, and only for orders that fill at once. Default: false." }
                }),
                &["side", "symbol", "qty"],
            ),
        )
        .with_annotations(annotations(false, false, false, true)),
        Tool::new(
            "cancel_paper_order",
            "Changes local data: cancels a waiting PAPER order, after first checking whether it already filled.",
            schema_obj(
                json!({
                    "order_id": { "type": "string", "description": "Client order ID to cancel." }
                }),
                &["order_id"],
            ),
        )
        .with_annotations(annotations(false, true, true, true)),
    ];
    tools.extend(crate::watchlists::tool_defs());
    tools
}

// ---------------------------------------------------------------------------
// Argument parsing & shared helpers
// ---------------------------------------------------------------------------

pub(crate) fn required_str<'a>(
    args: &'a Map<String, Value>,
    key: &str,
) -> Result<&'a str, ToolError> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ToolError::invalid(format!("missing or invalid string parameter `{key}`")))
}

/// A parameter that is "on" or "off". Without it, it is on.
fn is_on(args: &Map<String, Value>, name: &str) -> Result<bool, ToolError> {
    match args.get(name).map(Value::as_str) {
        None | Some(Some("on")) => Ok(true),
        Some(Some("off")) => Ok(false),
        Some(_) => Err(ToolError::invalid(format!(
            "parameter `{name}` must be \"on\" or \"off\""
        ))),
    }
}

pub(crate) fn optional_str<'a>(args: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub(crate) fn optional_usize(
    args: &Map<String, Value>,
    key: &str,
    default: usize,
    min: usize,
    max: usize,
) -> Result<usize, ToolError> {
    let Some(raw) = args.get(key) else {
        return Ok(default);
    };
    let val = raw.as_u64().ok_or_else(|| {
        ToolError::invalid(format!("parameter `{key}` must be a non-negative integer"))
    })?;
    let clamped = usize::try_from(val)
        .map_err(|_| ToolError::invalid(format!("parameter `{key}` overflows usize")))?;
    if clamped < min || clamped > max {
        return Err(ToolError::invalid(format!(
            "parameter `{key}` must be in [{min}, {max}], got {clamped}"
        )));
    }
    Ok(clamped)
}

fn parse_instrument(raw: &str) -> Result<InstrumentId, ToolError> {
    raw.parse::<InstrumentId>()
        .map_err(|e| ToolError::invalid(format!("invalid instrument `{raw}`: {e}")))
}

fn parse_side(raw: &str) -> Result<Side, ToolError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "buy" => Ok(Side::Buy),
        "sell" => Ok(Side::Sell),
        other => Err(ToolError::invalid(format!(
            "invalid side `{other}`: expected `buy` or `sell`"
        ))),
    }
}

fn parse_positive_decimal(raw: &str, field: &str) -> Result<Decimal, ToolError> {
    let dec = Decimal::from_str(raw.trim()).map_err(|e| {
        ToolError::invalid(format!(
            "invalid exact decimal for `{field}` ({raw:?}): {e}"
        ))
    })?;
    if dec <= Decimal::ZERO {
        return Err(ToolError::invalid(format!(
            "`{field}` must be strictly positive, got {dec}"
        )));
    }
    Ok(dec)
}

fn parse_bar_kind(resolution: &str) -> Result<SegmentKind, ToolError> {
    match resolution.trim().to_ascii_lowercase().as_str() {
        "1d" | "d" | "day" | "daily" | "bars_1d" => Ok(SegmentKind::Bars1d),
        "1m" | "m" | "min" | "minute" | "bars_1m" => Ok(SegmentKind::Bars1m),
        other => Err(ToolError::invalid(format!(
            "unsupported bar vault resolution `{other}`: expected `1d`/`bars_1d` or `1m`/`bars_1m`"
        ))),
    }
}

/// The bar size of a test, which can also be given as a vault resolution.
fn parse_time_frame(resolution: &str) -> Result<TimeFrame, ToolError> {
    parse_bar_kind(resolution)
        .map(TimeFrame::from)
        .or_else(|_| TimeFrame::parse(resolution).map_err(ToolError::invalid))
}

fn parse_export_kind(raw: &str) -> Result<SegmentKind, ToolError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "bars_1d" | "1d" => Ok(SegmentKind::Bars1d),
        "bars_1m" | "1m" => Ok(SegmentKind::Bars1m),
        "ticks" => Ok(SegmentKind::Ticks),
        "book_l2" => Err(ToolError::invalid(
            "`book_l2` export is not supported over MCP in v1",
        )),
        other => Err(ToolError::invalid(format!(
            "unknown segment kind `{other}`: expected `bars_1d`, `bars_1m`, or `ticks`"
        ))),
    }
}

/// Cost model for an order tool call, honouring its optional `intraday` argument.
fn order_cost_model(
    charges: PriceList,
    args: &Map<String, Value>,
    instrument: &InstrumentId,
) -> Result<CostModel, ToolError> {
    let intraday = match args.get("intraday") {
        None | Some(Value::Null) => false,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| ToolError::invalid("parameter `intraday` must be true or false"))?,
    };
    charges.for_order(instrument, intraday).ok_or_else(|| {
        ToolError::invalid(format!(
            "`intraday` applies only to Indian (NSE/BSE) symbols, got {instrument}"
        ))
    })
}

fn next_order_id() -> String {
    let ts_ns = WallClock::new().now_ns();
    let seq = ORDER_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("mcp-paper-{ts_ns}-{seq}")
}

fn bar_to_json(bar: &stockwise_types::Bar) -> Value {
    json!({
        "instrument": bar.instrument.to_string(),
        "open_ts_ns": bar.open_ts_ns,
        "close_ts_ns": bar.close_ts_ns,
        "open": bar.open.as_decimal().to_string(),
        "high": bar.high.as_decimal().to_string(),
        "low": bar.low.as_decimal().to_string(),
        "close": bar.close.as_decimal().to_string(),
        "volume": bar.volume.to_string(),
    })
}

pub(crate) fn tick_to_json(tick: &stockwise_types::Tick) -> Value {
    json!({
        "instrument": tick.instrument.to_string(),
        "ts_ns": tick.ts_ns,
        "last": tick.last.as_decimal().to_string(),
        "size": tick.size.as_decimal().to_string(),
        "bid": tick.bid.map(|p| p.as_decimal().to_string()),
        "ask": tick.ask.map(|p| p.as_decimal().to_string()),
        "spread": tick.spread().map(|d| d.to_string()),
        "mid": tick.mid().map(|d| d.to_string()),
        "session": tick.session,
    })
}

// ---------------------------------------------------------------------------
// Tool implementations
// ---------------------------------------------------------------------------

async fn tool_get_quote(ctx: &McpContext, args: &Map<String, Value>) -> Result<Value, ToolError> {
    let symbol = required_str(args, "symbol")?;
    let instrument = parse_instrument(symbol)?;
    let router = ctx
        .router
        .as_ref()
        .ok_or_else(|| ToolError::offline(OFFLINE))?;
    let (tick, about) = crate::quote::quote(router, &instrument)
        .await
        .map_err(saying(format!("failed to fetch quote for {instrument}")))?;
    let mut obj = tick_to_json(&tick);
    if let Some(map) = obj.as_object_mut() {
        map.extend(about);
        map.insert("symbol".into(), json!(instrument.symbol()));
        map.insert("venue".into(), json!(instrument.venue()));
        map.insert("disclaimer".into(), json!(DISCLAIMER));
    }
    Ok(obj)
}

async fn tool_get_bars(ctx: &McpContext, args: &Map<String, Value>) -> Result<Value, ToolError> {
    let symbol = required_str(args, "symbol")?;
    let instrument = parse_instrument(symbol)?;
    let resolution = optional_str(args, "resolution").unwrap_or("1d");
    ranges::ensure_offered(resolution)?;
    let part = Part::of(args, 100)?;
    let summary = args.get("summary") == Some(&json!(true));
    if summary || part.skip > 0 || ["from", "to"].iter().any(|key| args.contains_key(*key)) {
        return bars_of_days(ctx, args, &instrument, resolution, part).await;
    }
    let limit = part.limit;

    let now = stockwise_venues::http::now_ts_ns();
    let mut old = Vec::new();
    let answer = |source: &str, bars: &[Bar], note: Option<String>| {
        #[allow(unused_mut)]
        let mut body = json!({
            "symbol": instrument.to_string(),
            "resolution": resolution,
            "source": source,
            "currency": bars.first().and_then(|b| Some(b.instrument.quote_currency().ok()?.code().to_string())),
            "count": bars.len(),
            "first_day": bars.first().map(|b| history::session_date(&b.instrument, b.open_ts_ns)),
            "last_day": bars.last().map(|b| history::session_date(&b.instrument, b.open_ts_ns)),
            "note": note,
            "cut": (bars.len() == limit).then(|| ranges::newest_only(limit)),
            "bars": bars.iter().map(dated_bar).collect::<Vec<_>>(),
            "disclaimer": DISCLAIMER,
        });
        attach_nav_metadata(&mut body, &instrument, bars, now / 1_000_000_000);
        body
    };
    // Why the saved bars cannot be read, for when there are no others.
    let mut unread = None;
    if let Ok(kind) = parse_bar_kind(resolution)
        && let Ok(mut bars) = Vault::open(&ctx.vault_dir)
            .and_then(|vault| vault.read_bars(&instrument, kind, i64::MIN, i64::MAX))
            .map_err(|why| unread = Some(why))
        && let Some(last) = bars.last()
    {
        let latest = crate::bars::is_latest(kind, last, now);
        if bars.len() > limit {
            bars = bars.split_off(bars.len() - limit);
        }
        if latest {
            return Ok(answer("vault", &bars, None));
        }
        old = bars;
    }

    let fetched = match &ctx.router {
        Some(router) => match router
            .fetch_bars_and_odd(&instrument, resolution, limit)
            .await
        {
            Ok((bars, odd)) if bars.is_empty() && !old.is_empty() => {
                let mut why = vec![format!(
                    "the venue returned no usable bars for {instrument}"
                )];
                why.extend(history::odd_texts(&instrument, &odd));
                Err(ToolError::new("venue", why.join(": ")))
            }
            Ok(answer) => Ok(answer),
            Err(e) => Err(ToolError::caused_by(
                &e,
                format!("failed to fetch bars for {instrument}: {e}"),
            )),
        },
        None => Err(ToolError::offline(
            "the live router is not enabled (offline mode)",
        )),
    };
    match (fetched, old.last()) {
        (Ok((bars, odd)), _) => {
            let late = bars.last().filter(|last| {
                parse_bar_kind(resolution) == Ok(SegmentKind::Bars1d)
                    && !crate::bars::is_latest(SegmentKind::Bars1d, last, now)
            });
            let mut notes = history::odd_texts(&instrument, &odd);
            notes.extend(late.map(crate::bars::late_venue_note));
            let note = (!notes.is_empty()).then(|| notes.join(". "));
            Ok(answer("live", &bars, note))
        }
        (Err(why), Some(last)) => {
            let note = crate::bars::old_bars_note(last, now, &why.message);
            Ok(answer("vault", &old, Some(note)))
        }
        (Err(why), None) => Err(match unread {
            Some(newer) if newer.is_newer() => plain(newer),
            _ => why.reworded(|why| {
                format!("no local vault bars found for {instrument} ({resolution}): {why}")
            }),
        }),
    }
}

/// A bar with its day, which a model cannot work out from nanoseconds.
fn dated_bar(bar: &Bar) -> Value {
    let mut row = bar_to_json(bar);
    row["day"] = json!(history::session_date(&bar.instrument, bar.open_ts_ns));
    row
}

/// `get_bars` for the days between `from` and `to`.
async fn bars_of_days(
    ctx: &McpContext,
    args: &Map<String, Value>,
    instrument: &InstrumentId,
    resolution: &str,
    part: Part,
) -> Result<Value, ToolError> {
    let summary = ranges::wants_summary(args)?;
    let range = history::range_of(instrument, date_args(args)?);
    if range.0.is_none() && part.skip > 0 {
        return Err(ToolError::invalid(
            "`skip` needs `from`, the first day of the period",
        ));
    }
    let kind = parse_bar_kind(resolution).ok();
    let found = ranges::bars(ctx, instrument, resolution, kind, range, part.limit).await?;
    let (mut bars, mut notes) = (found.bars, found.notes);
    notes.extend(ranges::what_is_missing(
        instrument, resolution, range, &bars,
    ));
    let currency = bars
        .first()
        .and_then(|bar| Some(bar.instrument.quote_currency().ok()?.code().to_string()));
    let mut answer = json!({
        "symbol": instrument.to_string(),
        "resolution": resolution,
        "source": found.source,
        "currency": currency,
        "disclaimer": DISCLAIMER,
    });
    if summary {
        answer["total"] = json!(bars.len());
        answer["summary"] = json!(ranges::summary(&bars));
    } else {
        let cut = if range.0.is_some() {
            answer["total"] = json!(bars.len());
            let (rows, cut) = part.take(bars)?;
            bars = rows;
            cut
        } else {
            let more = bars.len() >= part.limit;
            bars.drain(..bars.len().saturating_sub(part.limit));
            more.then(|| ranges::newest_only(part.limit))
        };
        answer["count"] = json!(bars.len());
        answer["cut"] = json!(cut);
        answer["bars"] = bars.iter().map(dated_bar).collect();
    }
    answer["note"] = json!((!notes.is_empty()).then(|| notes.join(". ")));
    attach_nav_metadata(
        &mut answer,
        instrument,
        &bars,
        stockwise_venues::http::now_ts_ns() / 1_000_000_000,
    );
    Ok(answer)
}

fn attach_nav_metadata(body: &mut Value, instrument: &InstrumentId, bars: &[Bar], now_s: i64) {
    #[cfg(feature = "personal")]
    if instrument.is_amfi_fund() {
        let Some(map) = body.as_object_mut() else {
            return;
        };
        map.insert("series_kind".into(), json!("nav_line"));
        map.insert("nav_source".into(), json!(stockwise_venues::AMFI_ID));
        if let Some(cov) = stockwise_venues::nav_coverage_from_bars(bars, now_s) {
            map.insert("last_date".into(), json!(cov.last_date.to_string()));
            map.insert("missing_weekdays".into(), json!(cov.missing_weekdays));
            map.insert(
                "missing_weekdays_label".into(),
                json!(stockwise_venues::MISSING_WEEKDAYS_LABEL),
            );
            map.insert(
                "trailing_lag_weekdays".into(),
                json!(cov.trailing_lag_weekdays),
            );
            let nav_note = format!(
                "daily NAV line (not OHLC candles; source: {}, last date: {}, {})",
                stockwise_venues::AMFI_ID,
                cov.last_date,
                cov.format_note()
            );
            let existing = map
                .get("note")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let combined = match existing {
                Some(prev) => format!("{prev}. {nav_note}"),
                None => nav_note,
            };
            map.insert("note".into(), json!(combined));
        }
    }
    #[cfg(not(feature = "personal"))]
    let _ = (body, instrument, bars, now_s);
}

async fn tool_get_orderbook(
    ctx: &McpContext,
    args: &Map<String, Value>,
) -> Result<Value, ToolError> {
    let symbol = required_str(args, "symbol")?;
    let instrument = parse_instrument(symbol)?;
    let depth = optional_usize(args, "depth", 10, 1, 100)?;
    let router = ctx
        .router
        .as_ref()
        .ok_or_else(|| ToolError::offline(OFFLINE))?;
    let book = router
        .fetch_book(&instrument, depth)
        .await
        .map_err(saying(format!(
            "failed to fetch order book for {instrument}"
        )))?;
    Ok(book_to_json(&book))
}

pub(crate) fn book_to_json(book: &OrderBookL2) -> Value {
    let instrument = &book.instrument;
    let bids: Vec<Value> = book
        .bids
        .iter()
        .map(|l| json!({ "price": l.price.as_decimal().to_string(), "qty": l.qty.as_decimal().to_string() }))
        .collect();
    let asks: Vec<Value> = book
        .asks
        .iter()
        .map(|l| json!({ "price": l.price.as_decimal().to_string(), "qty": l.qty.as_decimal().to_string() }))
        .collect();
    json!({
        "symbol": instrument.to_string(),
        "venue": instrument.venue(),
        "ts_ns": book.ts_ns,
        "spread": book.spread().map(|d| d.to_string()),
        "mid": book.mid().map(|d| d.to_string()),
        "bids": bids,
        "asks": asks,
        "disclaimer": DISCLAIMER,
    })
}

/// Inspect every venue against `backend` without ever reading or exposing secret values.
pub(crate) fn list_venues_with_backend(backend: &dyn SecretBackend) -> Value {
    let venues: Vec<Value> = build_venue_catalog()
        .into_iter()
        .map(|meta| {
            let (configured, keyring_status) = if !meta.requires_auth {
                (true, "not_required")
            } else {
                match backend.get(&venue_account_key(meta.id)) {
                    Ok(Some(raw)) if is_real(&raw) => (true, "configured"),
                    Ok(Some(_)) => (false, "placeholder_or_empty"),
                    Ok(None) => (false, "not_configured"),
                    Err(_) => (false, "unavailable"),
                }
            };
            json!({
                "id": meta.id,
                "name": meta.name,
                "market": meta.market,
                "supports_market_data": meta.supports_market_data,
                "supports_execution": meta.supports_execution,
                "supports_paper": meta.supports_paper,
                "requires_auth": meta.requires_auth,
                "configured": configured,
                "keyring_status": keyring_status,
                "default_endpoint": meta.default_endpoint,
            })
        })
        .collect();
    json!({
        "backend": backend.name(),
        "count": venues.len(),
        "venues": venues,
        "note": "Credential values are never returned over MCP. No tool sends an order to a broker.",
    })
}

fn tool_vault_list(ctx: &McpContext, args: &Map<String, Value>) -> Result<Value, ToolError> {
    let filter = optional_str(args, "symbol")
        .map(parse_instrument)
        .transpose()?;
    let vault = Vault::open(&ctx.vault_dir).map_err(saying("failed to open vault"))?;
    let segments = vault
        .list_segments(filter.as_ref())
        .map_err(saying("failed to list vault segments"))?;
    Ok(json!({
        "vault_dir": ctx.vault_dir.display().to_string(),
        "count": segments.len(),
        "segments": segments,
    }))
}

fn date_args(args: &Map<String, Value>) -> Result<(Option<i64>, Option<i64>), ToolError> {
    history::date_range(optional_str(args, "from"), optional_str(args, "to"))
        // It names the options of the commands.
        .map_err(|why| ToolError::invalid(why.replace("`--", "`")))
}

async fn tool_vault_pull(ctx: &McpContext, args: &Map<String, Value>) -> Result<Value, ToolError> {
    let symbol = required_str(args, "symbol")?;
    let instrument = parse_instrument(symbol)?;
    let resolution = optional_str(args, "resolution").unwrap_or("1d");
    let kind = parse_bar_kind(resolution)?;
    let (from, to) = history::range_of(&instrument, date_args(args)?);
    let router = ctx
        .router
        .as_ref()
        .ok_or_else(|| ToolError::offline(OFFLINE))?;
    let vault = Vault::open(&ctx.vault_dir).map_err(saying("failed to open vault"))?;
    let now = stockwise_venues::http::now_ts_ns();
    let end = to.unwrap_or(now);
    let notes = Notes::default();
    let start = history::start_of(router, &vault, &instrument, kind, from, end, &notes)
        .await
        .map_err(whole)?;
    let synced = history::sync(
        router,
        &vault,
        &instrument,
        kind,
        start,
        end.min(now),
        &notes,
    )
    .await
    .map_err(whole)?;
    let bars = vault
        .read_bars(&instrument, kind, start, end)
        .map_err(saying("failed to read vault bars"))?;
    Ok(json!({
        "symbol": instrument.to_string(),
        "resolution": resolution,
        "kind": kind.as_str(),
        "new_bars": synced.new_bars,
        "redownloaded": synced.redownloaded,
        "bars_in_range": bars.len(),
        "first_day": bars.first().map(|b| history::session_date(&b.instrument, b.open_ts_ns)),
        "last_day": bars.last().map(|b| history::session_date(&b.instrument, b.open_ts_ns)),
        "notes": notes.take(),
        "disclaimer": DISCLAIMER,
    }))
}

fn tool_vault_verify(ctx: &McpContext, args: &Map<String, Value>) -> Result<Value, ToolError> {
    let filter = optional_str(args, "symbol")
        .map(parse_instrument)
        .transpose()?;
    let vault = Vault::open(&ctx.vault_dir).map_err(saying("failed to open vault"))?;
    let results = vault
        .verify_all(filter.as_ref())
        .map_err(saying("vault verification failed"))?;
    let total = results.len();
    let ok_count = results.iter().filter(|r| r.ok).count();
    let failed_count = total - ok_count;
    Ok(json!({
        "vault_dir": ctx.vault_dir.display().to_string(),
        "total": total,
        "ok_count": ok_count,
        "failed_count": failed_count,
        "all_ok": failed_count == 0,
        "results": results,
    }))
}

fn tool_vault_export(ctx: &McpContext, args: &Map<String, Value>) -> Result<Value, ToolError> {
    let symbol = required_str(args, "symbol")?;
    let instrument = parse_instrument(symbol)?;
    let kind_raw = optional_str(args, "kind").unwrap_or("bars_1d");
    let kind = parse_export_kind(kind_raw)?;
    let format = optional_str(args, "format")
        .unwrap_or("json")
        .to_ascii_lowercase();
    if format != "json" && format != "csv" {
        return Err(ToolError::invalid(format!(
            "unsupported export format `{format}`: expected `json` or `csv`"
        )));
    }
    let part = Part::of(args, 200)?;
    let (from, to) = history::range_of(&instrument, date_args(args)?);
    let (from, to) = (from.unwrap_or(i64::MIN), to.unwrap_or(i64::MAX));

    let vault = Vault::open(&ctx.vault_dir).map_err(saying("failed to open vault"))?;
    match kind {
        SegmentKind::Bars1d | SegmentKind::Bars1m => {
            let bars = vault
                .read_bars(&instrument, kind, from, to)
                .map_err(saying("failed to read vault bars"))?;
            let total = bars.len();
            let (bars, cut) = part.take(bars)?;
            let data = if format == "csv" {
                let mut csv =
                    String::from("instrument,open_ts_ns,close_ts_ns,open,high,low,close,volume\n");
                for b in &bars {
                    csv.push_str(&format!(
                        "{},{},{},{},{},{},{},{}\n",
                        b.instrument,
                        b.open_ts_ns,
                        b.close_ts_ns,
                        b.open.as_decimal(),
                        b.high.as_decimal(),
                        b.low.as_decimal(),
                        b.close.as_decimal(),
                        b.volume
                    ));
                }
                Value::String(csv)
            } else {
                Value::Array(bars.iter().map(bar_to_json).collect())
            };
            Ok(json!({
                "symbol": instrument.to_string(),
                "kind": kind.as_str(),
                "format": format,
                "record_count": bars.len(),
                "total": total,
                "cut": cut,
                "data": data,
            }))
        }
        SegmentKind::Ticks => {
            let ticks = vault
                .read_ticks(&instrument, from, to)
                .map_err(saying("failed to read vault ticks"))?;
            let total = ticks.len();
            let (ticks, cut) = part.take(ticks)?;
            let data = if format == "csv" {
                let mut csv = String::from("instrument,ts_ns,last,size,bid,ask,session\n");
                for t in &ticks {
                    let bid = t
                        .bid
                        .map(|p| p.as_decimal().to_string())
                        .unwrap_or_default();
                    let ask = t
                        .ask
                        .map(|p| p.as_decimal().to_string())
                        .unwrap_or_default();
                    csv.push_str(&format!(
                        "{},{},{},{},{},{},{:?}\n",
                        t.instrument,
                        t.ts_ns,
                        t.last.as_decimal(),
                        t.size.as_decimal(),
                        bid,
                        ask,
                        t.session
                    ));
                }
                Value::String(csv)
            } else {
                Value::Array(ticks.iter().map(tick_to_json).collect())
            };
            Ok(json!({
                "symbol": instrument.to_string(),
                "kind": kind.as_str(),
                "format": format,
                "record_count": ticks.len(),
                "total": total,
                "cut": cut,
                "data": data,
            }))
        }
        SegmentKind::BookL2 => Err(ToolError::invalid(
            "`book_l2` export is not supported over MCP in v1",
        )),
    }
}

fn tool_list_strategies() -> Value {
    json!({
        "built_in": [
            {
                "id": "sma-cross",
                "kind": "sma_cross",
                "description": "Fast/slow Simple Moving Average crossover.",
                "defaults": { "fast": 10, "slow": 30 }
            },
            {
                "id": "rsi-reversion",
                "kind": "rsi_reversion",
                "description": "Wilder RSI mean-reversion.",
                "defaults": { "period": 14, "oversold": 30.0, "overbought": 70.0 }
            },
            {
                "id": "breakout",
                "kind": "breakout",
                "description": "Donchian-style channel breakout.",
                "defaults": { "lookback": 20 }
            }
        ],
        "toml_v2_schema": {
            "deny_unknown_fields": true,
            "required": {
                "name": "string (non-empty strategy name)",
                "kind": "sma_cross | rsi_reversion | breakout | rules | rebalance",
                "size_field": "exactly one of order_qty, size or risk_per_trade; none of them for rebalance"
            },
            "optional": {
                "format_version": "integer, 1: the format of the file; may be left out",
                "fast": "usize (sma_cross, 0 < fast < slow)",
                "slow": "usize (sma_cross)",
                "period": "usize (rsi_reversion, > 0)",
                "oversold": "f64 (rsi_reversion, 0 < oversold < overbought < 100)",
                "overbought": "f64 (rsi_reversion)",
                "lookback": "usize (breakout, > 0)",
                "order_qty": "string, a fixed quantity such as \"10\"",
                "size": "string, share of account equity per buy, such as \"20%\"",
                "risk_per_trade": "string, share of equity lost if the first stop is hit, such as \"1%\"; needs trailing_stop_pct, stop_loss_pct or atr_stop_mult",
                "trailing_stop_pct": "string, sell this many percent below the highest close since entry",
                "atr_stop_mult": "f64, sell this many ATRs below the highest close since entry",
                "atr_period": "usize (atr_stop_mult, default 14)",
                "stop_loss_pct, take_profit_pct": "strings such as \"8\" and \"20\", sell when a close is this many percent below or above the average price paid; at the next open, so not a limit order (not for rebalance)",
                "exit_after_bars": "usize, sell after the shares were held for this many bars (> 0, not for rebalance)",
                "max_drawdown_pct": "string, buy no more once the strategy's money is this many percent below its highest value at a close, such as \"15\"; it still sells",
                "wait_after_exit": "usize, ignore buy signals of this many bars after a sale, the bar of the sale included (> 0, not for rebalance)",
                "max_positions": "usize, hold at most this many symbols at once (> 0, not for rebalance). When more give a signal on one bar, the highest rank_by comes first, such as rank_by = \"return(126)\", else the order of the symbols",
                "side": "\"long\" (default), or \"short\" to sell borrowed shares first and buy them back later. In backtests only, not for rebalance, not for Indian shares. Signals and stops are turned around; for rules, entry says when to sell short and exit when to buy back",
                "borrow_rate": "string, what borrowing the shares costs in a year, such as \"3%\" (required with side = \"short\"; ask the user for the rate of their broker)",
                "entry, exit, filter": "lists of conditions such as \"close > sma(200)\" or \"rsi(14) < 30\" (rules)",
                "of SYMBOL": "in a condition or rank_by, looks at another symbol that is not traded, such as \"close of ^NSEI > sma(200) of ^NSEI\"; its bar counts once it has ended",
                "on SIZE": "in a condition or rank_by, looks at larger bars than those of the test, such as \"close on 1w > sma(30) on 1w\" on daily bars; a larger bar counts for the bars that begin after it is over. With another symbol: \"sma(40) on 1w of ^NSEI\"",
                "every, drift": "when to rebalance: \"week\", \"month\", \"quarter\" or \"year\", or points off target such as \"5%\"",
                "weights, hold_if, top, rank_by, min_trade": "rebalance: target weights and which symbols to hold"
            },
            "examples": {
                "sma_cross": "name = \"fast-sma\"\nkind = \"sma_cross\"\norder_qty = \"10\"\nfast = 5\nslow = 15\n",
                "rules": "name = \"dip\"\nkind = \"rules\"\nsize = \"20%\"\nentry = [\"rsi(14) < 30\", \"close > sma(200)\"]\nexit = [\"rsi(14) > 55\"]\n",
                "sized_by_risk": "name = \"trend\"\nkind = \"breakout\"\nrisk_per_trade = \"1%\"\ntrailing_stop_pct = \"8\"\n",
                "rebalance": "name = \"basket\"\nkind = \"rebalance\"\nevery = \"month\"\n"
            },
            "text": "check_strategy checks the text of such a file, and run_backtest tests it without a file; `strategy_text` in the answer is the text to save for `stockwise run`",
            "baskets": "give run_backtest several `symbols`, such as AAPL,MSFT,NVDA,AMZN, or run `stockwise backtest FILE --symbols AAPL,MSFT,NVDA,AMZN`"
        },
        "disclaimer": DISCLAIMER,
    })
}

/// Finished bars of the range: topped up first when the venues are reachable.
async fn backtest_bars(
    ctx: &McpContext,
    vault: &Vault,
    instrument: &InstrumentId,
    frame: TimeFrame,
    (from, to): (Option<i64>, Option<i64>),
    lead_ns: i64,
    notes: &Notes,
) -> Result<Vec<Bar>, ToolError> {
    if let Some(router) = &ctx.router {
        let range = (from, to);
        return frames::load(router, vault, instrument, frame, range, lead_ns, notes)
            .await
            .map_err(whole);
    }
    let kind = frame.base();
    let mut bars = vault
        .read_bars(
            instrument,
            kind,
            from.map_or(i64::MIN, |from| from.saturating_sub(lead_ns)),
            to.unwrap_or(i64::MAX),
        )
        .map_err(saying(format!(
            "failed to read vault bars for {instrument}"
        )))?;
    let now = stockwise_venues::http::now_ts_ns();
    bars.retain(|b| b.close_ts_ns <= now);
    if let Some(from) = from {
        bars.drain(..history::without_hole(&bars, from, kind));
    }
    history::warn_of_hole(instrument, &bars, kind, notes);
    // The vault can begin in the middle of a week.
    let known = Known::of(frame, None, to).at_the_end_of(&bars);
    frame.build(bars, known).map_err(ToolError::invalid)
}

/// Give the rules of `spec` the prices of the other `symbols` they look at, for a test over `events`.
/// Also returns what the user should know about those prices.
async fn with_references(
    ctx: &McpContext,
    vault: &Vault,
    spec: TomlStrategySpec,
    symbols: &[InstrumentId],
    frame: TimeFrame,
    events: &[MarketEvent],
    notes: &Notes,
) -> Result<(TomlStrategySpec, Vec<String>), ToolError> {
    let (mut all, mut warnings) = (Vec::new(), Vec::new());
    let Some(needed) = Needed::new(&spec, frame, events).filter(|_| !symbols.is_empty()) else {
        return Ok((spec, warnings));
    };
    let range = (Some(needed.from), Some(needed.end));
    for id in symbols {
        let bars = backtest_bars(ctx, vault, id, frame, range, needed.lead_ns, notes)
            .await
            .map_err(|e| e.reworded(|why| format!("{}: {why}", no_prices_text(id))))?;
        warnings.extend(needed.check(id, &bars).map_err(whole)?);
        all.extend(bars);
    }
    Ok((spec.with_references(all), warnings))
}

/// The symbols to test, and whether they were given as `symbols`.
fn backtest_symbols(args: &Map<String, Value>) -> Result<(Vec<InstrumentId>, bool), ToolError> {
    let (raw, several) = match (optional_str(args, "symbol"), optional_str(args, "symbols")) {
        (Some(one), None) => return Ok((vec![parse_instrument(one)?], false)),
        (None, Some(list)) => (list, true),
        _ => return Err(ToolError::invalid("give either `symbol` or `symbols`")),
    };
    let mut ids: Vec<InstrumentId> = Vec::new();
    for symbol in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let id = parse_instrument(symbol)?;
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    if ids.is_empty() {
        return Err(ToolError::invalid("no symbols in `symbols`"));
    }
    Ok((ids, several))
}

/// `strategy`, then those of `compare_with`, and whether there are any.
fn backtest_strategies(args: &Map<String, Value>) -> Result<(Vec<Source>, bool), ToolError> {
    let size = optional_str(args, "size");
    let given = crate::strategy_text::given(args)?;
    let mut all = vec![crate::strategy_text::one(given, size)?];
    let Some(others) = optional_str(args, "compare_with") else {
        return Ok((all, false));
    };
    all.extend(crate::strategy_text::several(others, size)?);
    if all.len() == 1 {
        return Err(ToolError::invalid("no strategies in `compare_with`"));
    }
    Ok((all, true))
}

/// The strategies of `sources`, ready for a test on `ids`. All are checked before anything is
/// downloaded.
fn load_strategies(
    sources: &[Source],
    args: &Map<String, Value>,
    order_qty: Qty,
    ids: &[InstrumentId],
    (limits, max_drawdown): (Option<&RiskLimits>, Option<Decimal>),
    frame: TimeFrame,
) -> Result<Vec<TomlStrategySpec>, ToolError> {
    let mut specs: Vec<TomlStrategySpec> = Vec::new();
    for source in sources {
        let strategy = source.label();
        let failed = || saying(format!("failed to resolve strategy `{strategy}`"));
        let mut spec = source.spec(order_qty).map_err(failed())?;
        if let Some(size) = optional_str(args, "size") {
            let refused = saying(format!("cannot use `size` {size} for `{strategy}`"));
            spec = spec.with_size(size).map_err(refused)?;
        }
        spec = spec
            .with_max_drawdown(max_drawdown)
            .map_err(failed())?
            .with_symbols(ids)
            .on_bars(frame.bar_size())
            .for_backtest();
        spec.check_symbols().map_err(failed())?;
        if let Some(limits) = limits {
            spec.check_limits(limits).map_err(failed())?;
        }
        if specs.iter().any(|s| s.name.trim() == spec.name.trim()) {
            return Err(ToolError::invalid(format!(
                "two of the strategies are called `{}`; give each file its own `name`",
                spec.name.trim()
            )));
        }
        specs.push(spec);
    }
    Ok(specs)
}

async fn tool_run_backtest(
    ctx: &McpContext,
    args: &Map<String, Value>,
) -> Result<Value, ToolError> {
    let (sources, compared) = backtest_strategies(args)?;
    let names: Vec<&str> = sources.iter().map(Source::label).collect();
    let (mut ids, listed) = backtest_symbols(args)?;
    // Only a test of one strategy on one `symbol` has some rules of its own.
    let several = listed || compared;
    if args.contains_key("qty") && args.contains_key("size") {
        return Err(ToolError::invalid("give either `qty` or `size`"));
    }
    let qty_raw = optional_str(args, "qty").unwrap_or("1");
    let resolution = optional_str(args, "resolution").unwrap_or("bars_1d");
    let frame = parse_time_frame(resolution)?;
    let kind = frame.base();
    let walkforward = args
        .get("walkforward")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let monte_carlo_iters = args
        .get("monte_carlo")
        .map(|v| {
            let n = v.as_u64().ok_or_else(|| {
                ToolError::invalid("parameter `monte_carlo` must be a positive integer")
            })?;
            if n == 0 || n > 10_000 {
                return Err(ToolError::invalid(
                    "parameter `monte_carlo` must be in [1, 10000]",
                ));
            }
            Ok(n as usize)
        })
        .transpose()?;
    let cpcv = crate::cpcv::requested(args)?;
    let count_dividends = is_on(args, "dividends")?;

    let fill_model = FillModel::from_options(
        optional_str(args, "slippage"),
        optional_str(args, "max_volume"),
        FillTiming::default(),
    )
    .map_err(plain)?
    .with_price_limits(is_on(args, "price_limits")?);

    let initial_cash = optional_str(args, "initial_cash")
        .map(|raw| parse_positive_decimal(raw, "initial_cash"))
        .transpose()?;
    let order_qty = Qty::new(parse_positive_decimal(qty_raw, "qty")?);

    // Exchange files are stored as traded: a split in them would look like a crash.
    if let Some(raw) = ids.iter().find(|id| id.venue().ends_with("-RAW")) {
        if !stockwise_venues::feeds::bhavcopy::ENABLED {
            return Err(ToolError::invalid(format!(
                "`{raw}` holds prices as traded, without splits, and cannot be tested in this version; use {}",
                raw.symbol()
            )));
        }
        return Err(ToolError::invalid(format!(
            "`{raw}` holds prices as traded, without splits; run `stockwise backtest {} --symbols {} --source {}` instead",
            if sources.iter().any(|source| source.text().is_some()) {
                "FILE".to_string()
            } else {
                names.join(" ")
            },
            raw.symbol(),
            raw.venue().trim_end_matches("-RAW").to_ascii_lowercase()
        )));
    }
    // What the symbols alone settle is refused before anything is downloaded.
    ctx.charges
        .for_all(&ids, ctx.default_currency)
        .map_err(ToolError::invalid)?;
    ids.iter()
        .try_for_each(|id| frame.ensure(id))
        .map_err(ToolError::invalid)?;

    let vault = Vault::open(&ctx.vault_dir).map_err(saying("failed to open vault"))?;
    let asked = date_args(args)?;
    // Coins are asked for from another moment of the day than shares.
    let starts = ids.iter().map(|id| history::range_of(id, asked).0);
    let first = starts.min().flatten();
    let notes = Notes::default();
    if frame == TimeFrame::M1 {
        notes.push("annualised ratios (Sharpe, Sortino) assume daily bars, not 1m".into());
    }
    let limits = || {
        ctx.limits().map_err(|why| {
            ToolError::invalid(format!(
                "the risk limits are not known, so no backtest can use them: {why}"
            ))
        })
    };
    let checked = several || args.contains_key("size") || {
        let spec = sources[0].spec(order_qty);
        spec.is_ok_and(|spec| spec.kind == StrategyKind::Rebalance)
    };
    let checked = checked.then(limits).transpose()?;
    let mut specs = load_strategies(
        &sources,
        args,
        order_qty,
        &ids,
        (checked.as_ref(), ctx.max_drawdown_pct),
        frame,
    )?;
    let mut looked_at = Vec::new();
    for (spec, strategy) in specs.iter().zip(&names) {
        let symbols = spec
            .reference_symbols()
            .map_err(saying(format!("failed to resolve strategy `{strategy}`")))?;
        if let Some(raw) = symbols.iter().find(|id| id.venue().ends_with("-RAW")) {
            return Err(ToolError::invalid(format!(
                "the rules look at {}, which holds prices as traded, without splits; use its usual symbol, such as INFY.NS",
                name(raw)
            )));
        }
        looked_at.push(symbols);
    }
    // Earlier bars get the indicators ready, so that the first day asked for can already trade. Several
    // strategies start on the day that suits the slowest of them.
    let warmups = specs.iter().map(TomlStrategySpec::warmup_bars);
    let warmup = warmups.max().unwrap_or(0);
    let lead_ns = frame.lead_ns(lead_bars(warmup));
    let mut all_events: Vec<MarketEvent> = Vec::new();
    for id in &mut ids {
        let range = history::range_of(id, asked);
        let bars = backtest_bars(ctx, &vault, id, frame, range, lead_ns, &notes).await?;
        frame
            .check_history(id, &bars, range.0, warmup)
            .map_err(ToolError::invalid)?;
        if bars.is_empty() {
            return Err(ToolError::invalid(format!(
                "no `{}` bars found in vault for {id}; run `vault_pull` first",
                kind.as_str()
            )));
        }
        let from = range.0.unwrap_or(i64::MIN);
        let asked = bars.iter().filter(|b| b.open_ts_ns >= from).count();
        if (several || args.contains_key("size")) && asked < 5 {
            return Err(ToolError::new(
                "error",
                format!("insufficient bars for backtest on {id}: got {asked}"),
            ));
        }
        // The bars say what the price feed quotes a listing in when its symbol does not.
        if let Some(unit) = bars[0].instrument.unit() {
            *id = id.clone().with_unit(unit);
        }
        all_events.extend(bars.into_iter().map(MarketEvent::Bar));
    }
    let symbols: Vec<String> = ids.iter().map(ToString::to_string).collect();
    let symbols = symbols.join(",");
    // Again, now that the price feed has named the currencies the symbols leave open.
    let market = ctx.charges.for_all(&ids, ctx.default_currency);
    let (cost_model, currency) = match market.map_err(ToolError::invalid)? {
        Some(market) => market,
        None if several => {
            return Err(ToolError::invalid(
                "the currency of the symbols is not known",
            ));
        }
        None => (
            ctx.charges.for_instrument(&ids[0]),
            ids[0].infer_currency(ctx.default_currency),
        ),
    };
    // Bars that end together keep the order in which the symbols were given, as in the CLI.
    all_events.sort_by_key(MarketEvent::ts_ns);
    let (earlier, events) = split_warmup(all_events, first, warmup);
    if events.is_empty() {
        return Err(ToolError::new(
            "error",
            format!("no bars of {symbols} in the asked dates"),
        ));
    }
    let mut dividends = DividendSet::new(count_dividends && !is_crypto(&cost_model));
    if dividends.counted {
        for id in ids.iter().filter(|id| !id.is_crypto_pair()) {
            let bars: Vec<Bar> = events
                .iter()
                .filter_map(|event| match event {
                    MarketEvent::Bar(bar) if bar.instrument == *id => Some(bar.clone()),
                    _ => None,
                })
                .collect();
            let (known, complete) =
                history::saved_dividends(&vault, id, kind, &bars).map_err(|e| {
                    whole(e).reworded(|why| format!("failed to read the dividends of {id}: {why}"))
                })?;
            dividends.add(id, known, complete);
        }
    }
    let late_signals = |spec: &TomlStrategySpec| -> Vec<String> {
        let warmup = spec.warmup_bars();
        let cold = cold_symbols(&earlier, &events, warmup);
        cold.iter()
            .map(|(id, bars)| {
                format!(
                    "the strategy needs {warmup} bars before its first signal and {id} has {bars} from \
                     before the test, so its signals can start late"
                )
            })
            .collect()
    };
    if !compared {
        late_signals(&specs[0])
            .into_iter()
            .for_each(|late| notes.push(late));
    }
    let mut about_references = Vec::new();
    for (spec, symbols) in specs.iter_mut().zip(&looked_at) {
        let (ready, about) =
            with_references(ctx, &vault, spec.clone(), symbols, frame, &events, &notes).await?;
        *spec = ready;
        about_references.push(about);
    }
    let cfg = ReplayConfig {
        initial_cash: match initial_cash {
            Some(cash) => Money::new(cash, currency),
            None => ctx.starting_cash.of(currency),
        },
        cost_model,
        risk_limits: limits()?,
        allow_short: ctx.allow_short,
        fill_timing: FillTiming::default(),
        fill_model,
        dividends,
    };

    let known = ids.iter().all(quote_currency_known);
    let index = match market_index(&ids).filter(|_| known) {
        None if several => Err("there is no index to compare these symbols with".to_string()),
        None => Err("there is no index to compare this symbol with".to_string()),
        Some(symbol) => {
            // From the first bar's open, as the CLI does: the index's first day counts too.
            let opens = events.iter().filter_map(|e| match e {
                MarketEvent::Bar(bar) => Some(bar.open_ts_ns),
                _ => None,
            });
            let range = (opens.min(), frame.last_of(&events));
            // The vault does not say whether its first week is whole. One that has a week before it is. What
            // is from before the test is left out of the comparison.
            let lead_ns = if frame == TimeFrame::W1 {
                frame.lead_ns(1)
            } else {
                0
            };
            let mut total = None;
            if let Some(better) =
                total_return_index(symbol).filter(|_| cfg.dividends.is_total_return())
            {
                let id = parse_instrument(better)?;
                total = backtest_bars(ctx, &vault, &id, frame, range, lead_ns, &notes)
                    .await
                    .ok()
                    .filter(|bars| covers_window(bars, &events));
            }
            let id = parse_instrument(symbol)?;
            let bars = match total {
                Some(bars) => Ok(bars),
                None => backtest_bars(ctx, &vault, &id, frame, range, lead_ns, &notes).await,
            };
            match bars {
                Ok(bars) if bars.is_empty() => Err(format!(
                    "run `vault_pull` for {symbol} to compare with the index"
                )),
                Err(e) => Err(format!("could not load the bars of {symbol}: {e}")),
                Ok(bars) => Ok(bars),
            }
        }
    };
    let checks = Checks {
        walkforward,
        monte_carlo: monte_carlo_iters,
        several,
    };
    let ground = Ground {
        earlier: &earlier,
        events: &events,
        cfg: &cfg,
    };
    let mut tested = Vec::with_capacity(specs.len());
    for ((spec, strategy), about) in specs.iter().zip(&names).zip(about_references) {
        let mut one = test_strategy(spec, strategy, &ground, &checks, index.clone())?;
        one.assessment.warnings.extend(about);
        // With one strategy they are in the notes already.
        let late = if compared {
            late_signals(spec)
        } else {
            Vec::new()
        };
        one.assessment.warnings.extend(late);
        tested.push(one);
    }

    let mut report = if compared {
        let candidates: Vec<Candidate<'_>> = tested
            .iter()
            .map(|one| Candidate {
                name: &one.result.strategy,
                returns: one.result.period_returns(),
                walk_forward: one.walk_forward.as_ref().and_then(|w| w.as_ref().ok()),
            })
            .collect();
        let drawn = tested[0].monte_carlo.as_ref();
        let cold = warmup.saturating_sub(period_count(&earlier));
        let together = compare_candidates(&candidates, cold, drawn.map(|m| (m.iterations, m.seed)));
        let mut report = to_object(&together)?;
        if cpcv {
            let tried = run_cpcv_all(&specs, &earlier, &events, &cfg)
                .map_err(saying("cross-validation failed"))?;
            report.insert("cpcv".into(), json!(tried));
        }
        let mut strategies = Vec::with_capacity(tested.len());
        for (one, source) in tested.iter().zip(&sources) {
            let mut one = one.report(&checks)?;
            if let Some(text) = source.text() {
                one.insert("strategy_text".into(), text.into());
            }
            // Those of several strategies are more than a model can read.
            one.remove("fills");
            if let Some(windows) = one.get_mut("walkforward") {
                leave_out(windows, &["fills"]);
            }
            strategies.push(one);
        }
        report.insert("strategies".into(), json!(strategies));
        report.insert(
            "fills_note".into(),
            "Only counted here. Test one strategy alone to see its fills.".into(),
        );
        report
    } else {
        let mut report = tested[0].report(&checks)?;
        let cpcv = cpcv
            .then(|| crate::cpcv::report(names[0], &specs[0], &earlier, &events, &cfg))
            .transpose()?;
        report.insert("cpcv".into(), json!(cpcv));
        if let Some(text) = sources[0].text() {
            report.insert("strategy_text".into(), text.into());
        }
        report
    };
    if let Some(log) = &ctx.test_log {
        let finished = Finished {
            ids: &ids,
            frame,
            events: &events,
            config: &cfg,
            cold: if compared {
                warmup.saturating_sub(period_count(&earlier))
            } else {
                0
            },
            options: TestCommand {
                from: optional_str(args, "from").map(str::to_string),
                fill_timing: cfg.fill_timing,
                fill_model,
                dividends: count_dividends,
                size: optional_str(args, "size").map(str::to_string),
                cash: initial_cash,
                walkforward,
                cpcv,
                monte_carlo: monte_carlo_iters.and_then(|n| u32::try_from(n).ok()),
                ..TestCommand::default()
            },
            qty: optional_str(args, "qty"),
        };
        let all = specs.iter().zip(&sources).zip(&tested);
        let all: Vec<_> = all
            .map(|((spec, source), one)| (spec, source, &one.result, &one.assessment))
            .collect();
        // A backtest must not fail because of the log.
        match crate::tested::note(log, &finished, &all) {
            Ok(before) => {
                report.insert("tested_before".into(), json!(before));
            }
            Err(why) => notes.push(format!("later backtests will not count this one: {why}")),
        }
    }
    let mut answer = to_object(&json!({
        "symbol": symbols,
        "resolution": if frame.is_built() { frame.name() } else { kind.as_str() },
        "bar_count": events.len(),
        "currency": currency.code(),
    }))?;
    answer.extend(report);
    answer.extend(to_object(&json!({
        "data_notes": notes.take(),
        "note": "Historical simulation results describe past sample data only and are not guarantees or forecasts of future performance.",
        "disclaimer": DISCLAIMER,
    }))?);
    Ok(Value::Object(answer))
}

/// What every strategy of one `run_backtest` is tested on.
struct Ground<'a> {
    earlier: &'a [MarketEvent],
    events: &'a [MarketEvent],
    cfg: &'a ReplayConfig,
}

/// The checks that were asked for beside the test.
struct Checks {
    walkforward: bool,
    monte_carlo: Option<usize>,
    /// Several symbols or strategies, whose walk-forward windows are those of the CLI.
    several: bool,
}

/// One strategy after its test.
struct Tested {
    result: ReplayResult,
    assessment: Assessment,
    /// `Err` says why there are no windows.
    walk_forward: Option<Result<WalkForwardReport, Value>>,
    monte_carlo: Option<MonteCarloSummary>,
    loss_limit: Option<LossLimitEffect>,
}

/// Take `keys` out of the results of each walk-forward window.
fn leave_out(walkforward: &mut Value, keys: &[&str]) {
    let folds = walkforward.get_mut("folds").and_then(Value::as_array_mut);
    for fold in folds.into_iter().flatten() {
        for part in ["in_sample", "out_of_sample"] {
            if let Some(result) = fold.get_mut(part).and_then(Value::as_object_mut) {
                result.retain(|key, _| !keys.contains(&key.as_str()));
            }
        }
    }
}

fn to_object(value: &impl serde::Serialize) -> Result<Map<String, Value>, ToolError> {
    match serde_json::to_value(value) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(other) => Err(ToolError::new("error", format!("not an object: {other}"))),
        Err(e) => Err(plain(e)),
    }
}

fn test_strategy(
    spec: &TomlStrategySpec,
    name: &str,
    ground: &Ground<'_>,
    checks: &Checks,
    index: Result<Vec<Bar>, String>,
) -> Result<Tested, ToolError> {
    let Ground {
        earlier,
        events,
        cfg,
    } = *ground;
    let cfg = &spec
        .config(cfg)
        .map_err(saying(format!("failed to resolve strategy `{name}`")))?;
    let mut strategy = spec
        .build_warm(earlier, cfg.initial_cash)
        .map_err(saying(format!("failed to resolve strategy `{name}`")))?;
    let result = run_replay_after(strategy.as_mut(), earlier, events, cfg)
        .map_err(saying("replay failed"))?;
    let walk_forward = checks.walkforward.then(|| {
        let days = period_count(events);
        let (least, train_len, test_len) = if checks.several {
            (40, (days / 2).max(20), (days / 5).max(10))
        } else {
            (10, days / 2, (days / 4).max(2))
        };
        if days < least {
            return Err(json!({
                "note": format!("walk-forward validation requires at least {least} bars"),
                "bar_count": days,
            }));
        }
        let warm = |before: &[MarketEvent]| spec.build_warm(before, cfg.initial_cash);
        let all = [earlier, events].concat();
        let first = earlier.len();
        run_walk_forward(&all, first, train_len, test_len, test_len, cfg, warm)
            .map_err(|e| json!({ "error": e.to_string() }))
    });
    let monte_carlo = checks.monte_carlo.and_then(|iters| {
        let returns = result.period_returns();
        monte_carlo_bootstrap(returns.get(1..).unwrap_or_default(), iters, 42)
    });
    let warnings = [strategy.warnings(), strategy.left_out()].concat();
    drop(strategy);
    let (warmup, ready) = (spec.warmup_bars(), period_count(earlier));
    let assessment = assess(&result, events, cfg, index, warmup, ready, warnings)
        .map_err(|e| ToolError::new("error", format!("comparison failed: {e}")))?;
    let loss_limit = loss_limit_effect(spec, &result, earlier, events, cfg)
        .map_err(saying("replay without the loss limit failed"))?;
    Ok(Tested {
        loss_limit,
        result,
        assessment,
        walk_forward,
        monte_carlo,
    })
}

impl Tested {
    fn report(&self, checks: &Checks) -> Result<Map<String, Value>, ToolError> {
        let result = &self.result;
        let walkforward = self.walk_forward.as_ref().map(|windows| match windows {
            Ok(report) => {
                let mut report = json!(report);
                // A value for each day of each window is too long for an AI app.
                leave_out(&mut report, &["equity_curve", "coins_only"]);
                report
            }
            Err(why) => why.clone(),
        });
        let monte_carlo = checks.monte_carlo.map(|_| match &self.monte_carlo {
            Some(summary) => json!(summary),
            None => json!({ "note": "insufficient equity observations for bootstrap" }),
        });
        let mut report = to_object(&json!({
            "strategy": result.strategy,
            "initial_cash": result.initial_cash,
            "final_equity": result.final_equity.to_string(),
            "total_return_pct": result.total_return_pct,
            "max_drawdown_pct": result.max_drawdown_pct,
            "sharpe": result.sharpe,
            "sortino": result.sortino,
            "psr": result.psr,
            "dsr": result.dsr,
            "trades": result.trades,
            "winning_trades": result.winning_trades,
            "win_rate": result.win_rate,
            "profit_factor": result.profit_factor,
            "total_fees": result.total_fees.to_string(),
            "total_dividends": result.total_dividends.to_string(),
            "dividend_payments": result.dividend_payments,
            "fill_count": result.fills.len(),
            "fills": result.fills,
            "rejected_orders": result.rejected_orders,
            "open_orders": result.open_orders,
            "fill_model": result.fill_model,
            "volume": result.volume,
            "short": result.short,
            "volume_unfilled_pct": result.volume.unfilled_pct().map(|pct| pct.round_dp(4).to_string()),
            "walkforward": walkforward,
            "monte_carlo": monte_carlo,
        }))?;
        report.extend(to_object(&self.assessment)?);
        if !result.fees_by_model.is_empty() {
            report.insert("fees_by_model".into(), json!(result.fees_by_model));
        }
        if let Some(limit) = &self.loss_limit {
            report.insert("loss_limit".into(), json!(limit));
        }
        Ok(report)
    }
}

async fn tool_settled_positions(ctx: &McpContext) -> Result<Value, ToolError> {
    let notes = Notes::default();
    let settled = orders::settle_waiting(ctx, &notes).await?;
    let mut out = tool_get_paper_positions(ctx)?;
    if let Some(map) = out.as_object_mut() {
        map.insert("filled_or_ended_now".into(), json!(settled));
        map.insert("notes".into(), json!(notes.take()));
    }
    Ok(out)
}

/// The ledger as saved, without checking waiting orders.
fn tool_get_paper_positions(ctx: &McpContext) -> Result<Value, ToolError> {
    saved_positions(&orders::open(ctx)?)
}

/// What [`tool_get_paper_positions`] says about `paper`.
pub(crate) fn saved_positions(paper: &PaperBackplane) -> Result<Value, ToolError> {
    let cash_balances = paper
        .cash_balances()
        .map_err(saying("failed to read paper cash balances"))?;
    let positions = paper
        .positions()
        .map_err(saying("failed to read paper positions"))?;
    let open_orders = paper
        .open_orders()
        .map_err(saying("failed to read waiting orders"))?;
    Ok(json!({
        "paper_only": true,
        "open_orders": with_notes(paper, &open_orders)?,
        "cash_balances": cash_balances,
        "positions": positions,
        "disclaimer": DISCLAIMER,
    }))
}

/// `orders` with the user's `note` and the `reason` of a strategy, where there is one.
fn with_notes<T: serde::Serialize>(
    paper: &PaperBackplane,
    orders: &[T],
) -> Result<Vec<Value>, ToolError> {
    let notes = paper
        .order_notes()
        .map_err(saying("failed to read the notes on paper orders"))?;
    let mut rows = Vec::with_capacity(orders.len());
    for order in orders {
        let mut row = json!(order);
        let found = row["client_order_id"].as_str().and_then(|id| notes.get(id));
        for (key, text) in found
            .into_iter()
            .flat_map(|n| [("note", &n.note), ("reason", &n.reason)])
        {
            if let Some(text) = text {
                row[key] = json!(text);
            }
        }
        rows.push(row);
    }
    Ok(rows)
}

fn tool_list_proposed_orders(
    ctx: &McpContext,
    args: &Map<String, Value>,
) -> Result<Value, ToolError> {
    let status = match optional_str(args, "status") {
        Some(raw) => Some(
            raw.parse::<stockwise_engine::ProposalStatus>()
                .map_err(|e| ToolError::invalid(e.to_string()))?,
        ),
        None => None,
    };
    let path = stockwise_engine::proposal_queue::path_beside(&ctx.paper_db_path);
    let now_ns = stockwise_bus::WallClock::new().now_ns();
    let proposals = match stockwise_engine::ProposalQueue::open_read_only(&path)
        .map_err(|e| ToolError::new("internal", format!("failed to read approval queue: {e}")))?
    {
        Some(queue) => queue.list_read_only(status, now_ns).map_err(|e| {
            ToolError::new("internal", format!("failed to query approval queue: {e}"))
        })?,
        None => Vec::new(),
    };
    Ok(json!({
        "paper_only": true,
        "read_only": true,
        "approval_required_in_terminal": true,
        "proposals": proposals,
        "disclaimer": DISCLAIMER,
    }))
}

fn tool_get_paper_fills(ctx: &McpContext, args: &Map<String, Value>) -> Result<Value, ToolError> {
    let order_id = optional_str(args, "order_id");
    let limit = optional_usize(args, "limit", 50, 1, 500)?;
    let paper = orders::look(ctx)?;
    let exists = paper.is_some();
    let fills = match paper {
        Some(paper) => {
            let fills = paper
                .recent_fills_filtered(order_id, limit)
                .map_err(saying("failed to read paper fills"))?;
            with_notes(&paper, &fills)?
        }
        None => Vec::new(),
    };
    Ok(json!({
        "paper_only": true,
        "ledger_exists": exists,
        "order_id_filter": order_id,
        "count": fills.len(),
        "fills": fills,
        "notes": [],
        "disclaimer": DISCLAIMER,
    }))
}

pub(crate) fn parse_order(
    charges: PriceList,
    args: &Map<String, Value>,
    client_order_id: String,
) -> Result<Order, ToolError> {
    let side = parse_side(required_str(args, "side")?)?;
    let instrument = parse_instrument(required_str(args, "symbol")?)?;
    let qty = Qty::new(parse_positive_decimal(required_str(args, "qty")?, "qty")?);
    let limit = optional_str(args, "limit")
        .map(|s| {
            let d = parse_positive_decimal(s, "limit")?;
            Price::try_new(d).map_err(|e| ToolError::invalid(format!("invalid limit price: {e}")))
        })
        .transpose()?;
    let cost_model = order_cost_model(charges, args, &instrument)?;
    Ok(Order {
        client_order_id,
        instrument,
        side,
        qty,
        limit,
        stop: None,
        cost_model,
    })
}

async fn tool_preview_order(
    ctx: &McpContext,
    args: &Map<String, Value>,
) -> Result<Value, ToolError> {
    let order = parse_order(ctx.charges, args, next_order_id())?;
    let notes = Notes::default();
    let outcome = orders::preview(ctx, &order, &notes).await?;
    let (qty, currency) = (order.qty.as_decimal(), outcome.currency);
    let price = order.limit.unwrap_or(outcome.reference_price);
    let costs = outcome.cost_model.estimate_order(
        order.side,
        price,
        order.qty,
        currency,
        order.limit.is_none(),
    );
    let waits = matches!(outcome.verdict, Ok(ExecutionEvent::Accepted { .. }));
    let reject_reason = match outcome.verdict {
        Ok(ExecutionEvent::Rejected { reason, .. }) => Some(reason),
        Err(why) => Some(why.message),
        Ok(_) => None,
    };
    // A refusal is still reported when its cost cannot be worked out.
    if reject_reason.is_none() && costs.is_none() {
        return Err(ToolError::invalid(
            "cannot estimate the order's cost: quantity out of range",
        ));
    }
    Ok(json!({
        "paper_only": true,
        "dry_run": true,
        "allowed": reject_reason.is_none(),
        "would_wait": waits,
        "reject_reason": reject_reason,
        "symbol": order.instrument.to_string(),
        "side": format!("{:?}", order.side).to_ascii_lowercase(),
        "qty": qty.to_string(),
        "order_type": order.order_type(),
        "reference_price": outcome.reference_price.as_decimal().to_string(),
        "estimated_notional": (price.as_decimal() * qty).to_string(),
        "costs": costs,
        "currency": currency.code(),
        "notes": notes.take(),
        "disclaimer": DISCLAIMER,
    }))
}

async fn tool_place_paper_order(
    ctx: &McpContext,
    args: &Map<String, Value>,
) -> Result<Value, ToolError> {
    let client_order_id = optional_str(args, "client_order_id")
        .map(ToString::to_string)
        .unwrap_or_else(next_order_id);
    let order = parse_order(ctx.charges, args, client_order_id)?;
    let notes = Notes::default();
    let outcome = orders::submit(ctx, &order, &notes).await?;
    let event = outcome
        .verdict
        .map_err(|e| e.reworded(|why| format!("paper order rejected: {why}")))?;
    if order.side == Side::Buy
        && !matches!(event, ExecutionEvent::Rejected { .. })
        && let Some(note) = order.cost_model.assumption()
    {
        notes.push(note.into());
    }
    Ok(json!({
        "paper_only": true,
        "client_order_id": order.client_order_id,
        "reference_price": outcome.reference_price.as_decimal().to_string(),
        "currency": outcome.currency.code(),
        "event": event,
        "filled_or_ended_now": outcome.settled,
        "notes": notes.take(),
        "disclaimer": DISCLAIMER,
    }))
}

async fn tool_cancel_paper_order(
    ctx: &McpContext,
    args: &Map<String, Value>,
) -> Result<Value, ToolError> {
    let order_id = required_str(args, "order_id")?;
    let notes = Notes::default();
    let settled = orders::settle_waiting(ctx, &notes).await?;
    let mut paper = orders::open(ctx)?;
    let event = paper.cancel_order(order_id).map_err(|e| {
        ToolError::caused_by(
            &e,
            format!(
                "failed to cancel paper order `{order_id}`: {e}; just filled or ended: {settled:?}"
            ),
        )
    })?;
    Ok(json!({
        "paper_only": true,
        "order_id": order_id,
        "event": event,
        "filled_or_ended_now": settled,
        "notes": notes.take(),
        "disclaimer": DISCLAIMER,
    }))
}

// ---------------------------------------------------------------------------
// Offline unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use stockwise_types::{OrderIntent, OrderType, TimeInForce};
    use stockwise_venues::{BinanceFeed, CoinbaseFeed, MemoryKeyring, YahooFeed};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A Yahoo-shaped venue on localhost.
    #[derive(Default)]
    struct Venue {
        /// Current price by Yahoo symbol; a missing symbol is a 404.
        prices: BTreeMap<String, String>,
        /// `(open time in seconds, low)` of the 1-minute bars of every symbol.
        minutes: Vec<(i64, i64)>,
        prev_close: Option<i64>,
        requests: Vec<String>,
    }

    fn reply(venue: &mut Venue, path: &str) -> (&'static str, String) {
        venue.requests.push(path.to_string());
        let symbol = path
            .split(['?', '/'])
            .find_map(|part| venue.prices.get(part));
        let Some(price) = symbol else {
            let gone = r#"{"chart":{"result":null,"error":{"code":"Not Found"}}}"#;
            return ("404 Not Found", gone.into());
        };
        let bars: &[(i64, i64)] = if path.contains("interval=1m") {
            &venue.minutes
        } else {
            &[]
        };
        let list = |f: &dyn Fn(&(i64, i64)) -> i64| {
            bars.iter()
                .map(|b| f(b).to_string())
                .collect::<Vec<_>>()
                .join(",")
        };
        let (ts, low, high) = (list(&|b| b.0), list(&|b| b.1), list(&|_| 100));
        let prev = venue
            .prev_close
            .map(|p| format!(r#","chartPreviousClose":{p}"#));
        let prev = prev.unwrap_or_default();
        let body = format!(
            r#"{{"chart":{{"result":[{{"meta":{{"regularMarketPrice":{price}{prev}}},"timestamp":[{ts}],"indicators":{{"quote":[{{"open":[{high}],"high":[{high}],"low":[{low}],"close":[{high}],"volume":[{high}]}}]}}}}]}}}}"#
        );
        ("200 OK", body)
    }

    /// Wait when a new quarter of an hour is about to begin. A share can come back split with it, so a quote from
    /// after that moment is not shown to an order until the next look, and a test of waiting orders would fail.
    async fn clear_of_a_new_quarter() {
        let since = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs() % 900;
        if since >= 895 {
            tokio::time::sleep(std::time::Duration::from_secs(901 - since)).await;
        }
    }

    /// `ctx` with quotes from a local venue.
    async fn quoted(
        mut ctx: McpContext,
        prices: &[(&str, &str)],
    ) -> (McpContext, Arc<Mutex<Venue>>) {
        clear_of_a_new_quarter().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let venue = Arc::new(Mutex::new(Venue {
            prices: prices
                .iter()
                .map(|(s, p)| (s.to_string(), p.to_string()))
                .collect(),
            ..Venue::default()
        }));
        let shared = venue.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0_u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let path = request.split_whitespace().nth(1).unwrap_or("");
                let (status, body) = reply(&mut shared.lock().unwrap(), path);
                let message = format!(
                    "HTTP/1.1 {status}\r\nretry-after: 0\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(message.as_bytes()).await;
            }
        });
        ctx.router = Some(KeylessRouter::from_feeds(
            BinanceFeed::with_base_url(&url).unwrap(),
            CoinbaseFeed::with_base_url(&url).unwrap(),
            YahooFeed::with_base_url(&url).unwrap(),
        ));
        (ctx, venue)
    }

    async fn call(server: &StockWiseMcpServer, tool: &str, a: Value) -> Value {
        server
            .dispatch_tool(tool, &args(a))
            .await
            .unwrap_or_else(|e| panic!("{tool}: {e:?}"))
    }

    #[tokio::test]
    async fn a_waiting_limit_fills_and_a_second_currency_is_seeded() {
        let dir = TempDir::new("waiting");
        let (ctx, venue) = quoted(test_ctx(&dir), &[("AAPL", "100"), ("RELIANCE.NS", "100")]).await;
        let server = StockWiseMcpServer::new(ctx);
        let buy = json!({ "side": "buy", "symbol": "AAPL", "qty": "1", "limit": "90" });
        let placed = call(&server, "place_paper_order", buy).await;
        assert!(placed["event"]["Accepted"].is_object(), "{placed}");
        let indian = json!({ "side": "buy", "symbol": "NSE:RELIANCE", "qty": "1" });
        let placed = call(&server, "place_paper_order", indian).await;
        assert!(placed["event"]["Filled"].is_object(), "{placed}");

        venue
            .lock()
            .unwrap()
            .prices
            .insert("AAPL".into(), "80".into());
        // A preview sees the fill and saves none of it.
        let sell = json!({ "side": "sell", "symbol": "AAPL", "qty": "1" });
        let preview = call(&server, "preview_order", sell).await;
        assert_eq!(preview["allowed"], true, "{preview}");
        let saved = tool_get_paper_positions(&server.ctx).unwrap();
        assert_eq!(saved["open_orders"].as_array().unwrap().len(), 1, "{saved}");

        let now = call(&server, "get_paper_positions", json!({})).await;
        assert_eq!(now["open_orders"], json!([]), "{now}");
        assert_eq!(now["positions"].as_array().unwrap().len(), 2, "{now}");
    }

    #[tokio::test]
    async fn an_old_loss_blocks_only_until_the_venue_says_where_today_began() {
        const DAY: i64 = 86_400 * 1_000_000_000;
        let dir = TempDir::new("start");
        let (mut ctx, venue) = quoted(test_ctx(&dir), &[("AAPL", "70"), ("MSFT", "10")]).await;
        ctx.risk_limits.max_daily_loss = dec!(500);
        let paper = PaperBackplane::open(&ctx.paper_db_path).unwrap();
        let mut paper = paper;
        paper
            .deposit(Money::new(dec!(100000), Currency::USD))
            .unwrap();
        // Bought weeks ago at 100 and never looked at since.
        let old = WallClock::new().now_ns() - 21 * DAY;
        let aapl: InstrumentId = "AAPL".parse().unwrap();
        let wait = OrderIntent::Submit {
            client_order_id: "old".into(),
            instrument: aapl.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(20)),
            order_type: OrderType::Market,
            tif: TimeInForce::Gtc,
        };
        let px = |v| Price::try_new(v).unwrap();
        let (free, none) = (CostModel::none(), BTreeMap::new());
        let limits = ctx.risk_limits;
        paper
            .submit_for_next_price(
                &wait,
                px(dec!(100)),
                Currency::USD,
                &free,
                &limits,
                &none,
                old,
            )
            .unwrap();
        let tick = stockwise_engine::fill::price_quote(aapl, px(dec!(100)), old);
        paper.on_market(&tick, &limits, &none, old).unwrap();
        drop(paper);

        let server = StockWiseMcpServer::new(ctx);
        let buy = json!({ "side": "buy", "symbol": "MSFT", "qty": "1" });
        let unsure = call(&server, "preview_order", buy.clone()).await;
        assert!(
            unsure.to_string().contains("today's loss of 600 "),
            "{unsure}"
        );
        venue.lock().unwrap().prev_close = Some(71);
        let preview = call(&server, "preview_order", buy).await;
        assert_eq!(preview["allowed"], true, "{preview}");
    }

    #[tokio::test]
    async fn a_wrong_clock_is_pointed_out() {
        let dir = TempDir::new("clock");
        let (ctx, _venue) = quoted(test_ctx(&dir), &[("AAPL", "100")]).await;
        let db = ctx.paper_db_path.clone();
        let server = StockWiseMcpServer::new(ctx);
        let buy = json!({ "side": "buy", "symbol": "AAPL", "qty": "1" });
        let warning = "clock is or was wrong";
        let placed = call(&server, "place_paper_order", buy.clone()).await;
        assert!(!placed.to_string().contains(warning), "{placed}");
        // As if that order had been sent with the clock three days ahead.
        rusqlite::Connection::open(db)
            .unwrap()
            .execute("UPDATE trading_day SET day = day + 3", [])
            .unwrap();
        let placed = call(&server, "place_paper_order", buy).await;
        assert!(placed.to_string().contains(warning), "{placed}");
    }

    #[tokio::test]
    async fn a_minute_bar_since_the_order_fills_it() {
        let dir = TempDir::new("minute");
        let (ctx, venue) = quoted(test_ctx(&dir), &[("AAPL", "100")]).await;
        let now = WallClock::new().now_ns();
        let mut paper = PaperBackplane::open(&ctx.paper_db_path).unwrap();
        paper
            .ensure_currency_cash(Money::new(dec!(100000), Currency::USD))
            .unwrap();
        let waiting = OrderIntent::Submit {
            client_order_id: "w".into(),
            instrument: parse_instrument("AAPL").unwrap(),
            side: Side::Buy,
            qty: Qty::new(dec!(1)),
            order_type: OrderType::Limit {
                price: Price::try_new(dec!(90)).unwrap(),
            },
            tif: TimeInForce::Gtc,
        };
        paper
            .submit_for_next_price(
                &waiting,
                Price::try_new(dec!(100)).unwrap(),
                Currency::USD,
                &CostModel::none(),
                &ctx.risk_limits,
                &BTreeMap::new(),
                now - 3_600_000_000_000,
            )
            .unwrap();
        drop(paper);
        venue.lock().unwrap().minutes = vec![((now / 60_000_000_000 - 30) * 60, 80)];
        let server = StockWiseMcpServer::new(ctx);
        let cancel = server
            .dispatch_tool("cancel_paper_order", &args(json!({ "order_id": "w" })))
            .await;
        let fills = call(&server, "get_paper_fills", json!({ "order_id": "w" })).await;
        assert_eq!(fills["count"], 1, "{fills} {cancel:?}");
    }

    #[tokio::test]
    async fn an_exit_does_not_need_prices_for_other_holdings() {
        let dir = TempDir::new("unpriced");
        let (ctx, venue) = quoted(test_ctx(&dir), &[("AAPL", "100"), ("MSFT", "100")]).await;
        let server = StockWiseMcpServer::new(ctx);
        for symbol in ["AAPL", "MSFT"] {
            let buy = json!({ "side": "buy", "symbol": symbol, "qty": "1" });
            call(&server, "place_paper_order", buy).await;
        }
        venue.lock().unwrap().prices.remove("MSFT");
        let more = json!({ "side": "buy", "symbol": "AAPL", "qty": "1" });
        let preview = call(&server, "preview_order", more.clone()).await;
        assert!(
            preview["reject_reason"].as_str().unwrap().contains("MSFT"),
            "{preview}"
        );
        let err = server
            .dispatch_tool("place_paper_order", &args(more))
            .await
            .unwrap_err();
        let clear = "stockwise order sell MSFT 1 --limit PRICE";
        assert!(format!("{err:?}").contains(clear), "{err:?}");
        let exit = json!({ "side": "sell", "symbol": "AAPL", "qty": "1" });
        let placed = call(&server, "place_paper_order", exit).await;
        assert!(placed["event"]["Filled"].is_object(), "{placed}");
    }

    #[tokio::test]
    async fn a_limit_or_a_saved_close_is_not_a_quote() {
        let dir = TempDir::new("no-quote");
        let ctx = test_ctx(&dir);
        seed_bars(&ctx, "AAPL", 5);
        let server = StockWiseMcpServer::new(ctx);
        let order = args(json!({ "side": "buy", "symbol": "AAPL", "qty": "1", "limit": "10" }));
        for tool in ["preview_order", "place_paper_order"] {
            let err = server.dispatch_tool(tool, &order).await.unwrap_err();
            assert!(format!("{err:?}").contains("no current quote"), "{err:?}");
        }
    }

    #[tokio::test]
    async fn vault_pull_takes_a_date_range_and_downloads_it_once() {
        let dir = TempDir::new("range");
        let (ctx, venue) = quoted(test_ctx(&dir), &[("AAPL", "100")]).await;
        let server = StockWiseMcpServer::new(ctx);
        let range = json!({ "symbol": "AAPL", "from": "2024-01-01", "to": "2024-02-01" });
        call(&server, "vault_pull", range).await;
        let asked = venue.lock().unwrap().requests.clone();
        assert!(asked[0].contains("period1=1704067200"), "{asked:?}");
        let bad = args(json!({ "symbol": "AAPL", "from": "yesterday" }));
        assert!(server.dispatch_tool("vault_pull", &bad).await.is_err());
    }

    #[test]
    fn every_tool_says_what_it_touches() {
        for tool in all_tools() {
            let hints = tool.annotations.as_ref().unwrap();
            let (read_only, destructive) = (hints.read_only_hint, hints.destructive_hint);
            assert!(
                read_only.is_some() && destructive.is_some(),
                "{}",
                tool.name
            );
            assert!(hints.idempotent_hint.is_some(), "{}", tool.name);
            let first = match tool.description.as_deref().unwrap() {
                d if d.starts_with("Only reads:") => true,
                d if d.starts_with("Changes local data:")
                    || d.starts_with("Places a PAPER order") =>
                {
                    false
                }
                other => panic!("{}: {other}", tool.name),
            };
            assert_eq!(read_only, Some(first), "{}", tool.name);
        }
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "stockwise-mcp-server-{tag}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn test_ctx(dir: &TempDir) -> McpContext {
        McpContext {
            vault_dir: dir.0.join("vault"),
            paper_db_path: dir.0.join("paper.db"),
            default_currency: Currency::USD,
            starting_cash: Default::default(),
            charges: stockwise_engine::PriceList::default(),
            risk_limits: RiskLimits {
                max_order_notional: dec!(50000),
                max_position_weight_pct: dec!(100),
                max_daily_loss: dec!(10000),
                kill_switch_armed: false,
            },
            risk_source: None,
            test_log: None,
            allow_short: false,
            max_drawdown_pct: None,
            router: None,
        }
    }

    #[tokio::test]
    async fn a_backtest_uses_the_limits_as_they_are_now() {
        let dir = TempDir::new("live-backtest");
        let mut ctx = test_ctx(&dir);
        seed_bars(&ctx, "AAPL", 60);
        let start = ctx.risk_limits;
        let now = Arc::new(std::sync::Mutex::new(Ok(start)));
        let read = Arc::clone(&now);
        ctx.risk_source = Some(Arc::new(move || read.lock().unwrap().clone()));
        let args = json!({"strategy": "breakout", "symbol": "AAPL"});
        let args = args.as_object().unwrap();
        let before = tool_run_backtest(&ctx, args).await.unwrap().to_string();
        *now.lock().unwrap() = Ok(RiskLimits {
            max_order_notional: dec!(1),
            ..start
        });
        let after = tool_run_backtest(&ctx, args).await.unwrap().to_string();
        let unfilled = "\"fill_count\":0,";
        assert!(!before.contains(unfilled), "{before}");
        assert!(after.contains(unfilled), "{after}");
        *now.lock().unwrap() = Err("line 3".into());
        let err = tool_run_backtest(&ctx, args).await.unwrap_err();
        assert!(err.message.contains("line 3"), "{err}");
    }

    fn seed_bars(ctx: &McpContext, symbol: &str, count: usize) -> InstrumentId {
        let instrument = parse_instrument(symbol).unwrap();
        let vault = Vault::open(&ctx.vault_dir).unwrap();
        let base_ts: i64 = 1_704_067_200_000_000_000; // 2024-01-01T00:00:00Z
        let day_ns: i64 = 86_400_000_000_000;
        let bars: Vec<Bar> = (0..count)
            .map(|i| {
                // Smooth rising-and-pullback wave to trigger SMA crossovers deterministically.
                let base =
                    dec!(100) + Decimal::from((i as i64) / 2) + Decimal::from(((i % 7) as i64) - 3);
                let open = Price::try_new(base).unwrap();
                let close =
                    Price::try_new(base + if i % 3 == 0 { dec!(2) } else { dec!(-1) }).unwrap();
                let high =
                    Price::try_new(open.as_decimal().max(close.as_decimal()) + dec!(1)).unwrap();
                let low =
                    Price::try_new(open.as_decimal().min(close.as_decimal()) - dec!(1)).unwrap();
                let open_ts_ns = base_ts + (i as i64) * day_ns;
                Bar {
                    instrument: instrument.clone(),
                    open_ts_ns,
                    close_ts_ns: open_ts_ns + day_ns - 1,
                    open,
                    high,
                    low,
                    close,
                    volume: dec!(10000) + Decimal::from(i as i64 * 100),
                }
            })
            .collect();
        vault
            .write_bars(&instrument, SegmentKind::Bars1d, &bars)
            .unwrap();
        instrument
    }

    fn args(val: Value) -> Map<String, Value> {
        val.as_object().cloned().unwrap_or_default()
    }

    #[tokio::test]
    async fn unsubscribing_forgets_the_address() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let dir = TempDir::new("reads");
        let server = StockWiseMcpServer::new(test_ctx(&dir));
        let session = Arc::clone(&server.session);
        let (client, end) = tokio::io::duplex(1 << 16);
        tokio::spawn(async move {
            let running = rmcp::serve_server(server, tokio::io::split(end)).await;
            let _ = running.unwrap().waiting().await;
        });
        let (read, mut write) = tokio::io::split(client);
        let mut lines = BufReader::new(read).lines();
        let mut ask = async |id: usize, method: &str, params: Value| {
            let request = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
            let ready = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
            let sent = if id == 0 {
                format!("{request}\n{ready}\n")
            } else {
                format!("{request}\n")
            };
            write.write_all(sent.as_bytes()).await.unwrap();
            loop {
                let line = lines.next_line().await.unwrap().unwrap();
                let answer: Value = serde_json::from_str(&line).unwrap();
                if answer["id"] == id {
                    assert!(answer["error"].is_null(), "{answer}");
                    return;
                }
            }
        };
        let hello = json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "test", "version": "0" },
        });
        ask(0, "initialize", hello).await;
        let risk = json!({ "uri": crate::streams::RISK_URI });
        ask(1, "resources/read", risk.clone()).await;
        assert!(session.reads.lock().unwrap().is_empty(), "not subscribed");
        ask(2, "resources/subscribe", risk.clone()).await;
        ask(3, "resources/read", risk.clone()).await;
        assert_eq!(session.reads.lock().unwrap().len(), 1);
        ask(4, "resources/unsubscribe", risk.clone()).await;
        assert!(session.reads.lock().unwrap().is_empty());
        assert!(session.following.lock().unwrap().is_empty());
    }

    #[test]
    fn exposes_exact_twenty_six_tools_with_valid_schemas() {
        assert_eq!(TOOL_NAMES.len(), 26);
        let tools = all_tools();
        assert_eq!(tools.len(), 26);

        let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
        assert_eq!(names.as_slice(), TOOL_NAMES);

        for tool in &tools {
            assert!(
                tool.description.as_deref().is_some_and(|d| !d.is_empty()),
                "tool `{}` missing description",
                tool.name
            );
            assert_eq!(tool.input_schema.get("type"), Some(&json!("object")));
            assert!(tool.input_schema.get("properties").is_some());
            // Ensure no live execution tool is exposed over MCP.
            assert!(
                !tool.name.contains("live"),
                "unexpected live tool: {}",
                tool.name
            );
        }
    }

    #[tokio::test]
    async fn list_venues_and_list_strategies_work_and_never_leak_secrets() {
        let dir = TempDir::new("venues-strats");
        let server = StockWiseMcpServer::new(test_ctx(&dir));

        let keyring = MemoryKeyring::new();
        let secret_token = "SUPER_SECRET_API_KEY_99999";
        keyring
            .set(
                &venue_account_key("alpaca"),
                &format!(r#"{{"api_key":"{secret_token}","api_secret":"TOP_SECRET_VALUE"}}"#),
            )
            .unwrap();

        let venues_val = list_venues_with_backend(&keyring);
        let serialized = venues_val.to_string();
        assert_eq!(venues_val["count"], 11);
        assert!(!serialized.contains(secret_token));
        assert!(!serialized.contains("TOP_SECRET_VALUE"));
        let alpaca = venues_val["venues"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["id"] == "alpaca")
            .unwrap();
        assert_eq!(alpaca["configured"], true);
        assert_eq!(alpaca["keyring_status"], "configured");

        let strategies = server
            .dispatch_tool("list_strategies", &Map::new())
            .await
            .unwrap();
        let ids: Vec<&str> = strategies["built_in"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["sma-cross", "rsi-reversion", "breakout"]);
        assert_eq!(strategies["toml_v2_schema"]["deny_unknown_fields"], true);
        assert!(
            strategies["disclaimer"]
                .as_str()
                .unwrap()
                .contains("Not financial advice")
        );
    }

    #[tokio::test]
    async fn vault_list_verify_export_and_get_bars_from_seeded_segment() {
        let dir = TempDir::new("vault");
        let ctx = test_ctx(&dir);
        let inst = seed_bars(&ctx, "AAPL", 45);
        let server = StockWiseMcpServer::new(ctx);

        let listed = server
            .dispatch_tool("vault_list", &args(json!({ "symbol": "AAPL" })))
            .await
            .unwrap();
        assert!(listed["count"].as_u64().unwrap() >= 1);

        let verified = server
            .dispatch_tool("vault_verify", &args(json!({ "symbol": "AAPL" })))
            .await
            .unwrap();
        assert_eq!(verified["all_ok"], true);
        assert_eq!(verified["failed_count"], 0);

        let exported_json = server
            .dispatch_tool(
                "vault_export",
                &args(json!({ "symbol": "AAPL", "kind": "bars_1d", "format": "json" })),
            )
            .await
            .unwrap();
        assert_eq!(exported_json["record_count"], 45);
        assert_eq!(exported_json["data"].as_array().unwrap().len(), 45);

        let exported_csv = server
            .dispatch_tool(
                "vault_export",
                &args(json!({ "symbol": "AAPL", "kind": "bars_1d", "format": "csv" })),
            )
            .await
            .unwrap();
        let csv = exported_csv["data"].as_str().unwrap();
        assert!(csv.starts_with("instrument,open_ts_ns,close_ts_ns,open,high,low,close,volume\n"));
        assert!(csv.contains(&inst.to_string()));
        assert_eq!(csv.lines().count(), 46);

        let bars = server
            .dispatch_tool(
                "get_bars",
                &args(json!({ "symbol": "AAPL", "resolution": "1d", "limit": 10 })),
            )
            .await
            .unwrap();
        assert_eq!(bars["source"], "vault");
        assert_eq!(bars["count"], 10);
    }

    #[tokio::test]
    async fn run_backtest_begins_with_the_cash_of_the_settings_unless_told() {
        let dir = TempDir::new("backtest-cash");
        let mut ctx = test_ctx(&dir);
        let chosen = Money::new(dec!(20000), Currency::USD);
        ctx.starting_cash.choose(chosen).unwrap();
        seed_bars(&ctx, "AAPL", 60);
        let server = StockWiseMcpServer::new(ctx);
        let mut params = args(json!({ "strategy": "sma-cross", "symbol": "AAPL" }));
        let own = server.dispatch_tool("run_backtest", &params).await.unwrap();
        assert_eq!(own["initial_cash"], json!(chosen));
        params.insert("initial_cash".into(), json!("50000"));
        let told = server.dispatch_tool("run_backtest", &params).await.unwrap();
        assert_eq!(told["initial_cash"]["amount"], "50000");
    }

    #[tokio::test]
    async fn run_backtest_is_deterministic_with_walkforward_and_monte_carlo() {
        let dir = TempDir::new("backtest");
        let ctx = test_ctx(&dir);
        seed_bars(&ctx, "AAPL", 60);
        let server = StockWiseMcpServer::new(ctx);

        let params = args(json!({
            "strategy": "sma-cross",
            "symbol": "AAPL",
            "initial_cash": "100000",
            "qty": "5",
            "walkforward": true,
            "monte_carlo": 50
        }));

        let run1 = server.dispatch_tool("run_backtest", &params).await.unwrap();
        let run2 = server.dispatch_tool("run_backtest", &params).await.unwrap();
        assert_eq!(run1["final_equity"], run2["final_equity"]);
        assert_eq!(run1["total_fees"], run2["total_fees"]);
        assert_eq!(run1["trades"], run2["trades"]);
        // The first 30 of the 60 bars get the slow average ready.
        assert_eq!(run1["bar_count"], 30);
        assert!(run1["walkforward"].is_object());
        assert!(run1["monte_carlo"].is_object());
        assert!(run1["disclaimer"].as_str().unwrap().contains("educational"));
        assert!(run1["note"].as_str().unwrap().contains("not guarantees"));
    }

    #[tokio::test]
    async fn run_backtest_without_venues_names_a_gap_in_the_test() {
        let dir = TempDir::new("backtest-gap");
        let ctx = test_ctx(&dir);
        let kind = SegmentKind::Bars1d;
        let vault = Vault::open(&ctx.vault_dir).unwrap();
        let whole = seed_bars(&ctx, "AAPL", 90);
        let mut bars = vault.read_bars(&whole, kind, 0, i64::MAX).unwrap();
        bars.drain(20..40);
        for bar in &mut bars {
            bar.instrument = parse_instrument("GAPS").unwrap();
        }
        vault.write_bars(&bars[0].instrument, kind, &bars).unwrap();
        let server = StockWiseMcpServer::new(ctx);
        for (symbol, from, named) in [
            ("GAPS", "2024-01-01", true),
            ("GAPS", "2024-02-12", false),
            ("AAPL", "2024-01-01", false),
        ] {
            let params = args(json!({ "strategy": "breakout", "symbol": symbol, "from": from }));
            let run = server.dispatch_tool("run_backtest", &params).await.unwrap();
            let notes = run["data_notes"].to_string();
            assert_eq!(
                notes.contains("across that gap"),
                named,
                "{symbol}: {notes}"
            );
        }
    }

    #[tokio::test]
    async fn run_backtest_compares_with_holding_and_explains_refusals() {
        let dir = TempDir::new("backtest-context");
        let mut ctx = test_ctx(&dir);
        seed_bars(&ctx, "AAPL", 60);
        let params = args(json!({ "strategy": "breakout", "symbol": "AAPL" }));
        let run = StockWiseMcpServer::new(ctx.clone())
            .dispatch_tool("run_backtest", &params)
            .await
            .unwrap();
        // 20 bars get the strategy ready. Then an open of 113 with 5 bps of slippage: 884 shares at
        // 113.0565, and a last close of 128.
        assert_eq!(run["buy_and_hold"]["final_equity"], "113210.0540");
        assert!(run["index_note"].as_str().unwrap().contains("^GSPC"));
        assert!(run["no_trades_reason"].is_null());

        seed_bars(&ctx, "^GSPC", 60);
        ctx.risk_limits.max_order_notional = dec!(5);
        let run = StockWiseMcpServer::new(ctx)
            .dispatch_tool("run_backtest", &params)
            .await
            .unwrap();
        assert_eq!(run["index"]["symbol"], "AUTO:^GSPC");
        assert!(run["verdict"].as_str().unwrap().contains("the S&P 500"));
        assert_eq!(run["refused"][0]["setting"], "max_order_notional");
        assert_eq!(run["refused"][0]["count"], run["rejected_orders"]);
        assert!(run["no_trades_reason"].is_string());
    }

    #[tokio::test]
    async fn run_backtest_limits_large_orders_by_volume() {
        let dir = TempDir::new("backtest-volume");
        let mut ctx = test_ctx(&dir);
        // Volumes from 10,000 up, prices from 100 up.
        seed_bars(&ctx, "AAPL", 60);
        ctx.risk_limits.max_order_notional = dec!(100_000_000);
        ctx.risk_limits.max_position_weight_pct = dec!(100);
        let server = StockWiseMcpServer::new(ctx);
        let run = async |extra: Value| {
            let mut params = json!({
                "strategy": "breakout", "symbol": "AAPL", "qty": "5000", "initial_cash": "10000000"
            });
            let more = extra.as_object().unwrap().clone();
            params.as_object_mut().unwrap().extend(more);
            server.dispatch_tool("run_backtest", &args(params)).await
        };
        let limited = run(json!({})).await.unwrap();
        assert_eq!(limited["fill_model"]["name"], "square-root");
        assert_eq!(limited["volume"]["cut"][0]["qty"], "5000");
        let unfilled = limited["volume_unfilled_pct"].as_str().unwrap();
        assert!(unfilled.parse::<Decimal>().unwrap() > dec!(50));

        let half = run(json!({ "max_volume": "5%" })).await.unwrap();
        let first = |run: &Value| -> Decimal {
            let qty = run["fills"][0]["fill_qty"].as_str().unwrap();
            qty.parse().unwrap()
        };
        assert_eq!(first(&half), (first(&limited) / dec!(2)).floor());

        let fixed = run(json!({ "slippage": "fixed" })).await.unwrap();
        assert_eq!(first(&fixed), dec!(5000));
        assert_eq!(fixed["fill_model"], json!({ "name": "fixed" }));
        assert!(fixed["volume_unfilled_pct"].is_null());

        for bad in [
            json!({ "slippage": "fixed", "max_volume": "5%" }),
            json!({ "max_volume": "0%" }),
        ] {
            assert!(run(bad.clone()).await.is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn run_backtest_refuses_exchange_prices_stored_as_traded() {
        let dir = TempDir::new("raw");
        let server = StockWiseMcpServer::new(test_ctx(&dir));
        let params = args(json!({"strategy": "sma-cross", "symbol": "NSE-RAW:ACME.NS"}));
        let err = server.dispatch_tool("run_backtest", &params).await;
        let err = format!("{:?}", err.unwrap_err());
        let says = if stockwise_venues::feeds::bhavcopy::ENABLED {
            "--symbols ACME.NS --source nse"
        } else {
            "cannot be tested in this version; use ACME.NS"
        };
        assert!(err.contains(says), "{err}");
    }

    #[tokio::test]
    async fn run_backtest_says_what_dividends_added() {
        let dir = TempDir::new("backtest-dividends");
        let ctx = test_ctx(&dir);
        seed_bars(&ctx, "AAPL", 60);
        for index in ["^GSPC", "^SP500TR"] {
            seed_bars(&ctx, index, 60);
        }
        let run = |extra: Value| {
            let mut params = args(json!({ "strategy": "breakout", "symbol": "AAPL" }));
            params.extend(args(extra));
            let server = StockWiseMcpServer::new(ctx.clone());
            async move { server.dispatch_tool("run_backtest", &params).await }
        };
        let none = run(json!({})).await.unwrap();
        assert_eq!(none["dividends"]["missing"][0], "AUTO:AAPL");
        assert_eq!(none["index"]["symbol"], "AUTO:^GSPC");

        let aapl: InstrumentId = "AAPL".parse().unwrap();
        let kind = SegmentKind::Bars1d;
        let vault = Vault::open(&ctx.vault_dir).unwrap();
        let bars = vault.read_bars(&aapl, kind, i64::MIN, i64::MAX).unwrap();
        let all = (bars[0].open_ts_ns, bars[59].close_ts_ns);
        let paid = stockwise_types::Dividend {
            instrument: aapl.clone(),
            ex_ns: bars[30].open_ts_ns,
            amount: dec!(0.5),
        };
        vault
            .replace_dividends(&aapl, kind, all, &[paid], all)
            .unwrap();
        drop(vault);
        let on = run(json!({})).await.unwrap();
        // 884 shares, as without dividends.
        assert_eq!(on["buy_and_hold"]["final_equity"], "113652.0540");
        assert_eq!(on["dividends"]["buy_and_hold_received"], "442.0");
        assert_eq!(on["index"]["symbol"], "AUTO:^SP500TR");
        assert_eq!(on["index"]["includes_dividends"], true);

        let off = run(json!({ "dividends": "off" })).await.unwrap();
        assert_eq!(off["buy_and_hold"]["final_equity"], "113210.0540");
        assert_eq!(off["index"]["symbol"], "AUTO:^GSPC");
        assert!(run(json!({ "dividends": "maybe" })).await.is_err());
    }

    #[tokio::test]
    async fn preview_keeps_a_refusal_when_the_cost_cannot_be_estimated() {
        let dir = TempDir::new("dust");
        let (mut ctx, _venue) = quoted(test_ctx(&dir), &[("INFY.NS", "1000")]).await;
        PaperBackplane::open(&ctx.paper_db_path)
            .unwrap()
            .deposit(Money::new(dec!(100000), Currency::INR))
            .unwrap();
        let dust = args(json!({
            "side": "buy", "symbol": "NSE:INFY", "limit": "1000",
            "qty": "0.0000000000000000000000000001",
        }));
        let open = StockWiseMcpServer::new(ctx.clone());
        assert!(open.dispatch_tool("preview_order", &dust).await.is_err());

        ctx.risk_limits.kill_switch_armed = true;
        let halted = StockWiseMcpServer::new(ctx);
        let refused = halted.dispatch_tool("preview_order", &dust).await.unwrap();
        assert_eq!(refused["allowed"], false);
        assert!(refused["reject_reason"].is_string());
        assert!(refused["costs"].is_null());
    }

    #[tokio::test]
    async fn preview_order_and_paper_order_roundtrip() {
        let dir = TempDir::new("paper");
        let (mut ctx, _venue) = quoted(test_ctx(&dir), &[("AAPL", "102")]).await;

        // Seed starting paper cash.
        {
            let mut paper = PaperBackplane::open(&ctx.paper_db_path).unwrap();
            paper
                .deposit(Money::new(dec!(100000), Currency::USD))
                .unwrap();
        }

        let server = StockWiseMcpServer::new(ctx.clone());

        // 1. Valid preview
        let ok_preview = server
            .dispatch_tool(
                "preview_order",
                &args(json!({ "side": "buy", "symbol": "AAPL", "qty": "2" })),
            )
            .await
            .unwrap();
        assert_eq!(ok_preview["dry_run"], true);
        assert_eq!(ok_preview["costs"]["model"], "us-zero");
        assert_eq!(ok_preview["allowed"], true);
        assert_eq!(ok_preview["paper_only"], true);

        // 2. Exceeds max_order_notional
        let big_preview = server
            .dispatch_tool(
                "preview_order",
                &args(json!({ "side": "buy", "symbol": "AAPL", "qty": "1000" })),
            )
            .await
            .unwrap();
        assert_eq!(big_preview["allowed"], false);
        assert!(big_preview["reject_reason"].as_str().is_some());

        // 3. Kill switch armed blocks order preview
        ctx.risk_limits.kill_switch_armed = true;
        let halted_server = StockWiseMcpServer::new(ctx.clone());
        let halted_preview = halted_server
            .dispatch_tool(
                "preview_order",
                &args(json!({ "side": "buy", "symbol": "AAPL", "qty": "1" })),
            )
            .await
            .unwrap();
        assert_eq!(halted_preview["allowed"], false);
        assert!(
            halted_preview["reject_reason"]
                .as_str()
                .unwrap()
                .to_ascii_lowercase()
                .contains("kill switch")
        );

        // 4. Execute market buy paper order
        let placed = server
            .dispatch_tool(
                "place_paper_order",
                &args(json!({
                    "side": "buy",
                    "symbol": "AAPL",
                    "qty": "3",
                    "client_order_id": "test-buy-1"
                })),
            )
            .await
            .unwrap();
        assert_eq!(placed["paper_only"], true);
        assert_eq!(placed["client_order_id"], "test-buy-1");
        assert!(placed["event"]["Filled"].is_object());

        // 5. Inspect positions
        let positions = server
            .dispatch_tool("get_paper_positions", &Map::new())
            .await
            .unwrap();
        assert_eq!(positions["paper_only"], true);
        assert_eq!(positions["positions"].as_array().unwrap().len(), 1);

        // 6. Inspect fills filtered by order_id
        let fills = server
            .dispatch_tool(
                "get_paper_fills",
                &args(json!({ "order_id": "test-buy-1", "limit": 10 })),
            )
            .await
            .unwrap();
        assert_eq!(fills["count"], 1);
        assert_eq!(fills["fills"][0]["client_order_id"], "test-buy-1");

        // 7. Place a resting far-from-market limit order, then cancel it
        let resting = server
            .dispatch_tool(
                "place_paper_order",
                &args(json!({
                    "side": "buy",
                    "symbol": "AAPL",
                    "qty": "1",
                    "limit": "1.00",
                    "client_order_id": "test-rest-1"
                })),
            )
            .await
            .unwrap();
        assert!(
            resting["event"]["Accepted"].is_object()
                || resting["event"]["Open"].is_object()
                || resting["event"]["Submitted"].is_object()
                || resting["event"].is_object()
        );

        let cancelled = server
            .dispatch_tool(
                "cancel_paper_order",
                &args(json!({ "order_id": "test-rest-1" })),
            )
            .await
            .unwrap();
        assert_eq!(cancelled["paper_only"], true);
        assert_eq!(cancelled["order_id"], "test-rest-1");
        assert!(cancelled["event"]["Cancelled"].is_object());

        // 8. Unknown tool returns DispatchError::UnknownTool
        let unknown = server.dispatch_tool("place_live_order", &Map::new()).await;
        assert_eq!(unknown, Err(DispatchError::UnknownTool));
    }

    #[tokio::test]
    async fn intraday_argument_prices_preview_and_fill_alike() {
        let dir = TempDir::new("intraday");
        let (ctx, _venue) = quoted(test_ctx(&dir), &[("RELIANCE.NS", "100")]).await;
        PaperBackplane::open(&ctx.paper_db_path)
            .unwrap()
            .deposit(Money::new(dec!(100000), Currency::INR))
            .unwrap();
        let server = StockWiseMcpServer::new(ctx);
        let call = async |tool: &str, extra: Value| {
            let mut a = args(json!({ "side": "buy", "symbol": "NSE:RELIANCE", "qty": "10" }));
            a.extend(args(extra));
            server.dispatch_tool(tool, &a).await
        };

        for (extra, model) in [
            (json!({}), "in-delivery"),
            (json!({ "intraday": true }), "in-intraday"),
        ] {
            let preview = call("preview_order", extra.clone()).await.unwrap();
            let placed = call("place_paper_order", extra).await.unwrap();
            assert_eq!(preview["allowed"], true);
            assert_eq!(preview["costs"]["model"], model);
            assert_eq!(
                placed["event"]["Filled"]["fee"]["amount"],
                preview["costs"]["fees"]
            );
        }

        // A limit that would wait is refused by both tools.
        let waiting = json!({ "intraday": true, "limit": "1.00" });
        let preview = call("preview_order", waiting.clone()).await.unwrap();
        assert_eq!(preview["allowed"], false);
        assert!(call("place_paper_order", waiting).await.is_err());

        for bad in [
            json!({ "intraday": true, "symbol": "AAPL" }),
            json!({ "intraday": "true" }),
        ] {
            for tool in ["preview_order", "place_paper_order"] {
                assert!(call(tool, bad.clone()).await.is_err(), "{tool} {bad}");
            }
        }
    }

    #[tokio::test]
    async fn a_second_holding_in_the_same_currency_does_not_block_orders() {
        let dir = TempDir::new("second-holding");
        let (ctx, _venue) = quoted(test_ctx(&dir), &[("AAPL", "102"), ("MSFT", "102")]).await;
        PaperBackplane::open(&ctx.paper_db_path)
            .unwrap()
            .deposit(Money::new(dec!(100000), Currency::USD))
            .unwrap();
        let server = StockWiseMcpServer::new(ctx);
        for symbol in ["AAPL", "MSFT", "AAPL"] {
            let order = args(json!({ "side": "buy", "symbol": symbol, "qty": "1" }));
            let placed = server.dispatch_tool("place_paper_order", &order).await;
            assert!(
                placed
                    .as_ref()
                    .is_ok_and(|v| v["event"]["Filled"].is_object()),
                "{symbol}: {placed:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_loss_on_another_holding_counts_towards_the_daily_limit() {
        // Bought at 240 and now at 102: still held, then already sold.
        for sold in [false, true] {
            let dir = TempDir::new("holding-loss");
            let (ctx, _venue) = quoted(test_ctx(&dir), &[("AAPL", "102"), ("MSFT", "102")]).await;
            let mut paper = PaperBackplane::open(&ctx.paper_db_path).unwrap();
            paper
                .deposit(Money::new(dec!(100000), Currency::USD))
                .unwrap();
            let mut trades = vec![(Side::Buy, dec!(240))];
            if sold {
                trades.push((Side::Sell, dec!(102)));
            }
            for (side, price) in trades {
                let trade = OrderIntent::Submit {
                    client_order_id: format!("{side:?}"),
                    instrument: parse_instrument("MSFT").unwrap(),
                    side,
                    qty: Qty::new(dec!(100)),
                    order_type: OrderType::Market,
                    tif: TimeInForce::Day,
                };
                let price = Price::try_new(price).unwrap();
                let event = paper
                    .execute_order(
                        &trade,
                        price,
                        Currency::USD,
                        &CostModel::none(),
                        &ctx.risk_limits,
                    )
                    .unwrap();
                assert!(matches!(event, stockwise_types::ExecutionEvent::Filled(_)));
            }
            drop(paper);

            let server = StockWiseMcpServer::new(ctx);
            let order = args(json!({ "side": "buy", "symbol": "AAPL", "qty": "1" }));
            let preview = server.dispatch_tool("preview_order", &order).await.unwrap();
            assert_eq!(preview["allowed"], false, "sold={sold}: {preview}");
            let placed = server
                .dispatch_tool("place_paper_order", &order)
                .await
                .unwrap();
            assert!(
                placed["event"]["Rejected"].is_object(),
                "sold={sold}: {placed}"
            );
        }
    }

    #[tokio::test]
    async fn order_tools_refuse_unknown_prefixes_and_quote_currencies() {
        let dir = TempDir::new("bookable");
        let server = StockWiseMcpServer::new(test_ctx(&dir));
        for (symbol, want) in [
            ("KRAKEN:BTC-USD", "unknown exchange prefix"),
            ("VWRL.L", "quote currency"),
        ] {
            for tool in ["preview_order", "place_paper_order"] {
                let err = server
                    .dispatch_tool(
                        tool,
                        &args(
                            json!({ "side": "buy", "symbol": symbol, "qty": "1", "limit": "10" }),
                        ),
                    )
                    .await
                    .unwrap_err();
                assert!(
                    format!("{err:?}").contains(want),
                    "{tool} {symbol}: {err:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn offline_live_tools_return_clean_tool_errors() {
        let dir = TempDir::new("offline");
        let server = StockWiseMcpServer::new(test_ctx(&dir));

        for (tool, param) in [
            ("get_quote", json!({ "symbol": "AAPL" })),
            ("get_orderbook", json!({ "symbol": "BTCUSDT" })),
            ("vault_pull", json!({ "symbol": "AAPL" })),
        ] {
            let err = server.dispatch_tool(tool, &args(param)).await.unwrap_err();
            assert!(
                matches!(err, DispatchError::Tool(ref e) if e.code == "network" && e.message.contains("offline")),
                "unexpected error for `{tool}`: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn list_proposed_orders_is_strictly_read_only_and_exposes_no_approve_tool() {
        let dir = TempDir::new("proposals-ro");
        let ctx = test_ctx(&dir);
        let qpath = stockwise_engine::proposal_queue::path_beside(&ctx.paper_db_path);
        let server = StockWiseMcpServer::new(ctx);

        // Read-only metadata check: tool must be annotated read_only_hint = true, and no
        // approve/confirm tool exists anywhere on the server.
        let tools = all_tools();
        let tool = tools
            .iter()
            .find(|t| t.name == "list_proposed_orders")
            .expect("list_proposed_orders tool");
        assert_eq!(
            tool.annotations.as_ref().and_then(|a| a.read_only_hint),
            Some(true)
        );
        for t in &tools {
            assert!(
                !t.name.contains("approve") && !t.name.contains("confirm"),
                "unsafe MCP tool exposed: {}",
                t.name
            );
        }

        // Calling with no DB present must not create approval_queue.db.
        let empty = server
            .dispatch_tool("list_proposed_orders", &args(json!({})))
            .await
            .unwrap();
        assert!(!qpath.exists(), "list_proposed_orders must not create db");
        assert_eq!(empty["read_only"], true);
        assert_eq!(empty["approval_required_in_terminal"], true);
        assert_eq!(empty["proposals"], json!([]));

        // Seed a proposal and confirm it is returned without mutating status.
        let now_ns = stockwise_bus::WallClock::new().now_ns();
        let mut queue = stockwise_engine::ProposalQueue::open(&qpath).unwrap();
        queue
            .stage(stockwise_engine::NewProposal {
                strategy: "sma-cross".into(),
                instrument: "AAPL".parse().unwrap(),
                side: Side::Buy,
                qty: rust_decimal_macros::dec!(2),
                reference_price: rust_decimal_macros::dec!(180),
                currency: Currency::USD,
                order_type: stockwise_types::OrderType::Market,
                cost_model: "us-zero".into(),
                charges: stockwise_engine::Charges::default(),
                fees: rust_decimal_macros::dec!(0),
                exit_fees: rust_decimal_macros::dec!(0),
                breakeven_price: Some(rust_decimal_macros::dec!(180)),
                risk_verdict: stockwise_engine::RiskVerdict::Allowed,
                rationale: "signal".into(),
                created_ns: now_ns,
                expires_ns: now_ns + stockwise_engine::DEFAULT_TTL_NS,
            })
            .unwrap();
        let listed = server
            .dispatch_tool(
                "list_proposed_orders",
                &args(json!({ "status": "pending" })),
            )
            .await
            .unwrap();
        assert_eq!(listed["proposals"].as_array().unwrap().len(), 1);
        assert_eq!(listed["proposals"][0]["id"], "prop-1");
        assert_eq!(listed["proposals"][0]["status"], "pending");
    }
}
