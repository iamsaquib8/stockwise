//! Subscriptions to the live resources, over the real protocol and a venue on localhost.

mod common;

use common::{TempDir, offline};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use stockwise_mcp::runs::{RunFile, dir_beside};
use stockwise_mcp::{McpContext, StockWiseMcpServer, StreamSettings};
use stockwise_venues::{BinanceFeed, CoinbaseFeed, KeylessRouter, LiveConfig, YahooFeed};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines, ReadHalf};
use tokio::io::{DuplexStream, WriteHalf};

const QUOTES: &str = "stockwise://streams/quotes?symbols=AAPL";
const BOOK: &str = "stockwise://streams/orderbook/BINANCE:BTCUSDT";
const RISK: &str = "stockwise://risk/state";
const RUNS: &str = "stockwise://engine/runs";

/// Yahoo and Binance at once. `price` is the last price and the best bid.
#[derive(Default)]
struct Venue {
    price: AtomicU64,
    down: AtomicBool,
    /// It takes requests and does not answer them while this is set.
    stuck: AtomicBool,
    /// When it last traded, in seconds, in a session that is open now. `0` says nothing about time.
    traded_at: AtomicI64,
    requests: AtomicU64,
}

impl Venue {
    async fn start(price: u64) -> (Arc<Self>, KeylessRouter) {
        let venue = Arc::new(Self {
            price: price.into(),
            ..Self::default()
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let answering = Arc::clone(&venue);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0_u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                answering.requests.fetch_add(1, SeqCst);
                while answering.stuck.load(SeqCst) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                let p = answering.price.load(SeqCst);
                let body = if request.contains("/depth") {
                    json!({
                        "lastUpdateId": 1,
                        "bids": [[p.to_string(), "2"]],
                        "asks": [[(p + 1).to_string(), "3"]],
                    })
                } else {
                    let mut chart = common::priced(p.try_into().unwrap());
                    let at = answering.traded_at.load(SeqCst);
                    if at > 0 {
                        chart["meta"]["regularMarketTime"] = json!(at);
                        chart["meta"]["currentTradingPeriod"]["regular"] =
                            json!({ "start": at - 3600, "end": at + 7200 });
                    }
                    json!({ "chart": { "error": null, "result": [chart] } })
                };
                let status = if answering.down.load(SeqCst) {
                    "503 Down"
                } else {
                    "200 OK"
                };
                let body = body.to_string();
                let reply = format!(
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        let router = KeylessRouter::from_feeds(
            BinanceFeed::with_base_url(&url).unwrap(),
            CoinbaseFeed::with_base_url(&url).unwrap(),
            YahooFeed::with_base_url(&url).unwrap(),
        );
        (venue, router)
    }

    /// Whether nobody asks for anything during half a second.
    async fn is_quiet(&self) -> bool {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let before = self.requests.load(SeqCst);
        tokio::time::sleep(Duration::from_millis(500)).await;
        self.requests.load(SeqCst) == before
    }
}

fn settings() -> StreamSettings {
    StreamSettings {
        live: LiveConfig {
            poll_interval: Duration::ZERO,
            yahoo_url: "ws://127.0.0.1:1".into(),
            binance_url: "ws://127.0.0.1:1".into(),
            coinbase_url: "ws://127.0.0.1:1".into(),
            ..LiveConfig::default()
        },
        min_gap: Duration::from_millis(20),
        gather: Duration::from_millis(20),
        book_poll: Duration::from_millis(50),
        ..StreamSettings::default()
    }
}

/// One connection to a server, speaking JSON-RPC.
struct App {
    write: WriteHalf<DuplexStream>,
    lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
    next: u64,
    /// `_meta` of each request, for the newer protocol.
    meta: Option<Value>,
    updates: Vec<String>,
}

impl App {
    fn open(server: StockWiseMcpServer) -> Self {
        Self::open_with(server, 1 << 16)
    }

    /// The server can send no more than `ahead` bytes before the app reads them.
    fn open_with(server: StockWiseMcpServer, ahead: usize) -> Self {
        let (client, end) = tokio::io::duplex(ahead);
        tokio::spawn(async move {
            if let Ok(running) = rmcp::serve_server(server, tokio::io::split(end)).await {
                let _ = running.waiting().await;
            }
        });
        let (read, write) = tokio::io::split(client);
        Self {
            write,
            lines: BufReader::new(read).lines(),
            next: 0,
            meta: None,
            updates: Vec::new(),
        }
    }

    async fn connect(server: StockWiseMcpServer) -> (Self, Value) {
        let mut app = Self::open(server);
        let hello = app
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": { "name": "test", "version": "0" },
                }),
            )
            .await;
        app.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
            .await;
        (app, hello)
    }

    async fn send(&mut self, message: Value) {
        let line = format!("{message}\n");
        self.write.write_all(line.as_bytes()).await.unwrap();
    }

    async fn message(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(20), self.lines.next_line()).await;
        let line = line.expect("no message in time").unwrap().unwrap();
        let message: Value = serde_json::from_str(&line).unwrap();
        if message["method"] == "notifications/resources/updated" {
            let uri = message["params"]["uri"].as_str().unwrap();
            self.updates.push(uri.to_string());
        }
        message
    }

    async fn ask(&mut self, method: &str, mut params: Value) -> u64 {
        if let Some(meta) = &self.meta {
            params["_meta"] = meta.clone();
        }
        let id = self.next;
        self.next += 1;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await;
        id
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.ask(method, params).await;
        loop {
            let message = self.message().await;
            if message["id"] == id {
                return message;
            }
        }
    }

    async fn subscribe(&mut self, uri: &str) -> Value {
        self.request("resources/subscribe", json!({ "uri": uri }))
            .await
    }

    async fn read(&mut self, uri: &str) -> Value {
        let answer = self.request("resources/read", json!({ "uri": uri })).await;
        let text = answer["result"]["contents"][0]["text"].as_str();
        serde_json::from_str(text.unwrap_or_else(|| panic!("{answer}"))).unwrap()
    }

    /// Read `uri` after each update until `done`.
    async fn follow(&mut self, uri: &str, done: impl Fn(&Value) -> bool) -> Value {
        for _ in 0..200 {
            self.updates.clear();
            while !self.updates.iter().any(|u| u == uri) {
                self.message().await;
            }
            let value = self.read(uri).await;
            if done(&value) {
                return value;
            }
        }
        panic!("never seen on {uri}");
    }

    async fn updates_in(&mut self, time: Duration) -> usize {
        self.updates.clear();
        let end = tokio::time::Instant::now() + time;
        while tokio::time::timeout_at(end, self.message()).await.is_ok() {}
        self.updates.len()
    }
}

async fn online(dir: &TempDir, price: u64) -> (Arc<Venue>, McpContext) {
    let (venue, router) = Venue::start(price).await;
    let ctx = McpContext {
        router: Some(router),
        ..offline(dir)
    };
    (venue, ctx)
}

#[tokio::test]
async fn a_new_price_is_pushed_and_the_feed_stops_with_its_last_listener() {
    let dir = TempDir::new();
    let (venue, ctx) = online(&dir, 100).await;
    let server = StockWiseMcpServer::new(ctx).streaming(settings());
    let (mut app, hello) = App::connect(server).await;
    assert_eq!(
        hello["result"]["capabilities"]["resources"]["subscribe"],
        true
    );

    assert_eq!(app.read(QUOTES).await["quotes"][0]["feed"], "asked once");
    assert!(venue.is_quiet().await, "reading alone starts no feed");

    assert!(app.subscribe(QUOTES).await["error"].is_null());
    assert!(
        app.subscribe(QUOTES).await["error"].is_null(),
        "twice is once"
    );
    let row = |v: &Value| v["quotes"][0].clone();
    let first = app.follow(QUOTES, |v| row(v)["last"] == "100").await;
    assert_eq!(row(&first)["feed"], "polled");
    assert_eq!(row(&first)["late"], false);
    assert_eq!(row(&first)["currency"], "USD");
    venue.price.store(101, SeqCst);
    app.follow(QUOTES, |v| row(v)["last"] == "101").await;

    venue.down.store(true, SeqCst);
    let late = app.follow(QUOTES, |v| row(v)["late"] == true).await;
    assert_eq!(row(&late)["last"], "101", "the old price is still shown");
    let why = row(&late)["late_note"].as_str().unwrap().to_string();
    assert!(why.contains("does not answer"), "{why}");
    venue.down.store(false, SeqCst);
    app.follow(QUOTES, |v| row(v)["late"] == false).await;

    let gone = app
        .request("resources/unsubscribe", json!({ "uri": QUOTES }))
        .await;
    assert!(gone["error"].is_null());
    assert!(
        venue.is_quiet().await,
        "still polling after the last unsubscribe"
    );

    assert!(app.subscribe(QUOTES).await["error"].is_null());
    app.follow(QUOTES, |v| row(v)["last"] == "101").await;
    drop(app);
    assert!(
        venue.is_quiet().await,
        "still polling for an app that is gone"
    );
}

#[tokio::test]
async fn updates_keep_their_distance_and_unread_ones_end() {
    let dir = TempDir::new();
    let (venue, ctx) = online(&dir, 100).await;
    let busy = Arc::clone(&venue);
    tokio::spawn(async move {
        loop {
            busy.price.fetch_add(1, SeqCst);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    let slow = StreamSettings {
        min_gap: Duration::from_millis(400),
        ..settings()
    };
    let server = StockWiseMcpServer::new(ctx.clone()).streaming(slow);
    let (mut app, _) = App::connect(server).await;
    app.subscribe(BOOK).await;
    let updates = app.updates_in(Duration::from_millis(1800)).await;
    assert!((2..=5).contains(&updates), "{updates} updates");
    drop(app);

    let forgetful = StreamSettings {
        min_gap: Duration::from_millis(5),
        book_poll: Duration::from_millis(5),
        unread: Duration::from_millis(300),
        ..settings()
    };
    let server = StockWiseMcpServer::new(ctx).streaming(forgetful);
    let (mut app, _) = App::connect(server).await;
    app.subscribe(BOOK).await;
    // It reads nothing, so after a while there is nobody to send to.
    while app.updates_in(Duration::from_millis(700)).await > 0 {}
    assert!(venue.is_quiet().await);
    // It was only slow: reading brings the updates back.
    app.read(BOOK).await;
    assert!(app.updates_in(Duration::from_millis(300)).await > 0);
}

#[tokio::test]
async fn a_book_is_pushed_and_a_feed_without_one_says_so() {
    let dir = TempDir::new();
    let (venue, ctx) = online(&dir, 100).await;
    let server = StockWiseMcpServer::new(ctx).streaming(settings());
    let (mut app, _) = App::connect(server).await;

    let refused = app.subscribe("stockwise://streams/orderbook/AAPL").await;
    let why = refused["error"]["message"].as_str().unwrap();
    assert!(why.contains("no order book for AUTO:AAPL"), "{why}");
    let read = app.read("stockwise://streams/orderbook/AAPL").await;
    assert_eq!(read["book_available"], false);
    assert!(read["note"].as_str().unwrap().contains("Yahoo Finance"));
    assert_eq!(venue.requests.load(SeqCst), 0);

    app.subscribe(BOOK).await;
    let book = app.follow(BOOK, |v| v["bids"][0]["price"] == "100").await;
    assert_eq!(book["late"], false);
    assert_eq!(book["asks"][0]["qty"], "3");
    venue.price.store(105, SeqCst);
    app.follow(BOOK, |v| v["bids"][0]["price"] == "105").await;
    venue.down.store(true, SeqCst);
    let late = app.follow(BOOK, |v| v["late"] == true).await;
    assert!(late["note"].as_str().unwrap().contains("seconds old"));
}

#[tokio::test]
async fn limits_and_runs_are_pushed_without_any_quotes() {
    let dir = TempDir::new();
    let mut ctx = offline(&dir);
    let limits = Arc::new(Mutex::new(Ok(ctx.risk_limits)));
    let now = Arc::clone(&limits);
    ctx.risk_source = Some(Arc::new(move || now.lock().unwrap().clone()));
    let runs = dir_beside(&ctx.paper_db_path);
    let server = StockWiseMcpServer::new(ctx.clone()).streaming(settings());
    let (mut app, _) = App::connect(server).await;

    let offline = app.subscribe(QUOTES).await;
    assert!(
        offline["error"]["message"]
            .as_str()
            .unwrap()
            .contains("offline")
    );
    for uri in ["stockwise://paper/positions", "stockwise://nothing"] {
        assert!(!app.subscribe(uri).await["error"].is_null(), "{uri}");
    }
    app.subscribe(RISK).await;
    app.subscribe(RUNS).await;
    // One each at the start, in case something changed meanwhile.
    while !(app.updates.iter().any(|u| u == RISK) && app.updates.iter().any(|u| u == RUNS)) {
        app.message().await;
    }
    assert_eq!(app.updates_in(Duration::from_millis(200)).await, 0);

    let mut armed = ctx.risk_limits;
    armed.kill_switch_armed = true;
    *limits.lock().unwrap() = Ok(armed);
    app.follow(RISK, |v| v["limits"]["kill_switch_armed"] == true)
        .await;
    *limits.lock().unwrap() = Err("the settings file is gone".into());
    let lost = app.follow(RISK, |v| v["limits"].is_null()).await;
    assert_eq!(lost["error"], "the settings file is gone");

    let run = RunFile::start(&runs, "sma-cross", vec!["AUTO:AAPL".into()], "1d").unwrap();
    let seen = app.follow(RUNS, |v| v["count"] == 1).await;
    assert_eq!(seen["runs"][0]["strategy"], "sma-cross");
    assert_eq!(seen["runs"][0]["account"], "paper");
    run.decision("BUY 1 at market");
    app.follow(RUNS, |v| v["runs"][0]["last_decision"] == "BUY 1 at market")
        .await;
    drop(run);
    app.follow(RUNS, |v| v["count"] == 0).await;
}

#[tokio::test]
async fn the_number_of_subscriptions_is_limited_and_an_ended_one_makes_room() {
    let dir = TempDir::new();
    let (_venue, ctx) = online(&dir, 100).await;
    let server = StockWiseMcpServer::new(ctx).streaming(settings());
    let (mut app, _) = App::connect(server).await;
    let book = |n: u32| format!("stockwise://streams/orderbook/BINANCE:COIN{n}USDT");
    for n in 0..5 {
        assert!(app.subscribe(&book(n)).await["error"].is_null(), "{n}");
    }
    let refused = app.subscribe(&book(5)).await;
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("at most 5")
    );
    app.request("resources/unsubscribe", json!({ "uri": book(0) }))
        .await;
    let mut again = json!({ "error": 1 });
    for _ in 0..50 {
        again = app.subscribe(&book(5)).await;
        if again["error"].is_null() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(again["error"].is_null(), "{again}");
}

#[tokio::test]
async fn an_app_with_the_newer_protocol_listens() {
    let dir = TempDir::new();
    let (venue, ctx) = online(&dir, 100).await;
    let server = StockWiseMcpServer::new(ctx).streaming(settings());
    let mut app = App::open(server);
    app.meta = Some(newer());
    let uris = [QUOTES, "stockwise://streams/orderbook/AAPL"];
    let id = app
        .ask(
            "subscriptions/listen",
            json!({ "notifications": { "resourceSubscriptions": uris } }),
        )
        .await;
    let accepted = app.message().await;
    assert_eq!(
        accepted["params"]["notifications"]["resourceSubscriptions"],
        json!([QUOTES]),
        "{accepted}"
    );
    app.follow(QUOTES, |v| v["quotes"][0]["last"] == "100")
        .await;
    venue.price.store(102, SeqCst);
    app.follow(QUOTES, |v| v["quotes"][0]["last"] == "102")
        .await;
    let cancel = json!({ "requestId": id });
    app.send(json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": cancel }))
        .await;
    assert!(
        venue.is_quiet().await,
        "still polling after the app stopped listening"
    );
}

#[tokio::test]
async fn a_price_that_grows_old_in_an_open_market_is_called_late() {
    let dir = TempDir::new();
    let (venue, ctx) = online(&dir, 100).await;
    let now = stockwise_venues::history::now_ns() / 1_000_000_000;
    let server = StockWiseMcpServer::new(ctx).streaming(settings());
    let (mut app, _) = App::connect(server).await;

    venue.traded_at.store(now - 900, SeqCst);
    let once = app.read(QUOTES).await["quotes"][0].clone();
    assert_eq!(
        (&once["late"], &once["market_open"]),
        (&json!(true), &json!(true))
    );
    let why = once["late_note"].as_str().unwrap();
    assert!(why.contains("the market is open"), "{why}");

    // Nothing is traded and nothing fails, and still the app hears when the price is too old.
    venue.traded_at.store(now - 111, SeqCst);
    app.subscribe(QUOTES).await;
    let row = |v: &Value| v["quotes"][0].clone();
    let fresh = app.follow(QUOTES, |v| row(v)["last"] == "100").await;
    assert_eq!(row(&fresh)["late"], false);
    app.follow(QUOTES, |v| row(v)["late"] == true).await;
}

fn newer() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": { "name": "test", "version": "0" },
        "io.modelcontextprotocol/clientCapabilities": {},
    })
}

#[tokio::test]
async fn listening_to_too_much_keeps_what_fits() {
    let dir = TempDir::new();
    let (venue, ctx) = online(&dir, 100).await;
    let server = StockWiseMcpServer::new(ctx).streaming(settings());
    let mut app = App::open(server);
    app.meta = Some(newer());
    let book = |n: u32| format!("stockwise://streams/orderbook/BINANCE:COIN{n}USDT");
    let mut uris: Vec<String> = (0..6).map(book).collect();
    uris.insert(0, book(0));
    app.ask(
        "subscriptions/listen",
        json!({ "notifications": { "resourceSubscriptions": uris } }),
    )
    .await;
    let accepted = app.message().await;
    let accepted = &accepted["params"]["notifications"]["resourceSubscriptions"];
    let accepted: std::collections::BTreeSet<&str> = accepted
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u.as_str().unwrap())
        .collect();
    let first: Vec<String> = (0..5).map(book).collect();
    assert_eq!(accepted, first.iter().map(String::as_str).collect());
    app.updates_in(Duration::from_millis(300)).await;
    venue.price.store(105, SeqCst);
    app.updates_in(Duration::from_millis(500)).await;
    for uri in &first {
        assert!(app.updates.contains(uri), "{uri}: {:?}", app.updates);
    }
}

#[tokio::test]
async fn a_price_kept_over_a_restart_of_a_failing_feed_stays_late() {
    let dir = TempDir::new();
    let (venue, ctx) = online(&dir, 100).await;
    let server = StockWiseMcpServer::new(ctx).streaming(settings());
    let (mut app, _) = App::connect(server).await;
    let row = |v: &Value| v["quotes"][0].clone();
    app.subscribe(QUOTES).await;
    app.follow(QUOTES, |v| row(v)["last"] == "100").await;
    venue.down.store(true, SeqCst);
    app.follow(QUOTES, |v| row(v)["late"] == true).await;

    // Another symbol starts the feed again, and nothing answers it.
    venue.stuck.store(true, SeqCst);
    app.subscribe("stockwise://streams/quotes?symbols=MSFT")
        .await;
    let mut now = Value::Null;
    for _ in 0..200 {
        now = row(&app.read(QUOTES).await);
        assert_eq!(now["last"], "100", "{now}");
        assert_eq!(now["late"], true, "{now}");
        if now["feed"] == "connecting" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(now["feed"], "connecting", "the feed was not started again");

    venue.down.store(false, SeqCst);
    venue.stuck.store(false, SeqCst);
    app.follow(QUOTES, |v| row(v)["late"] == false).await;
}

#[tokio::test]
async fn a_book_that_is_answered_slowly_says_when_it_is_late_and_when_it_is_not() {
    let dir = TempDir::new();
    let (venue, ctx) = online(&dir, 100).await;
    let server = StockWiseMcpServer::new(ctx).streaming(settings());
    let (mut app, _) = App::connect(server).await;
    app.subscribe(BOOK).await;
    app.follow(BOOK, |v| v["bids"][0]["price"] == "100").await;

    venue.stuck.store(true, SeqCst);
    let late = app.follow(BOOK, |v| v["late"] == true).await;
    let why = late["note"].as_str().unwrap();
    assert!(why.contains("does not answer"), "{why}");
    assert_eq!(
        app.updates_in(Duration::from_millis(300)).await,
        0,
        "it is said once"
    );
    // The same prices as before.
    venue.stuck.store(false, SeqCst);
    app.follow(BOOK, |v| v["late"] == false).await;
}

#[tokio::test]
async fn what_an_app_was_promised_is_not_given_to_another() {
    let dir = TempDir::new();
    let (_venue, ctx) = online(&dir, 100).await;
    let server = StockWiseMcpServer::new(ctx).streaming(settings());
    let (mut other, _) = App::connect(server.clone()).await;
    let mut app = App::open_with(server, 64);
    app.meta = Some(newer());
    let book = |n: u32| format!("stockwise://streams/orderbook/BINANCE:COIN{n}USDT");
    let uris: Vec<String> = (0..5).map(book).collect();
    app.ask(
        "subscriptions/listen",
        json!({ "notifications": { "resourceSubscriptions": uris } }),
    )
    .await;
    // The answer is on its way: its first bytes are here and the others wait to be read.
    let first = app.lines.get_mut().fill_buf().await.unwrap();
    assert!(!first.is_empty());
    let refused = other.subscribe(&book(5)).await;

    let accepted = app.message().await;
    let accepted = &accepted["params"]["notifications"]["resourceSubscriptions"];
    assert_eq!(accepted.as_array().unwrap().len(), 5, "{accepted}");
    let next = app.message().await;
    assert_eq!(next["method"], "notifications/resources/updated", "{next}");
    let why = refused["error"]["message"].as_str().unwrap_or_default();
    assert!(why.contains("at most 5"), "{refused}");
}

/// An event stream of the HTTP server.
struct Events(reqwest::Response, String);

impl Events {
    async fn next(&mut self) -> Value {
        loop {
            while let Some((line, rest)) = self.1.split_once('\n') {
                let data = line.strip_prefix("data:").map(|d| d.trim().to_string());
                self.1 = rest.to_string();
                if let Some(value) = data.and_then(|d| serde_json::from_str(&d).ok()) {
                    return value;
                }
            }
            let chunk = tokio::time::timeout(Duration::from_secs(20), self.0.chunk());
            let chunk = chunk.await.expect("no event in time").unwrap();
            let chunk = chunk.expect("the stream ended");
            self.1.push_str(std::str::from_utf8(&chunk).unwrap());
        }
    }

    async fn updated(&mut self) {
        while self.next().await["method"] != "notifications/resources/updated" {}
    }
}

/// One app of the HTTP server.
struct HttpApp {
    url: String,
    http: reqwest::Client,
    session: Option<String>,
    version: &'static str,
}

impl HttpApp {
    fn new(url: &str, version: &'static str) -> Self {
        Self {
            url: url.into(),
            http: reqwest::Client::new(),
            session: None,
            version,
        }
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> reqwest::Response {
        let mut request = request
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", self.version);
        if let Some(session) = &self.session {
            request = request.header("Mcp-Session-Id", session);
        }
        let answer = request.send().await.unwrap();
        assert!(answer.status().is_success(), "{answer:?}");
        answer
    }

    async fn post(&self, message: Value) -> Events {
        let mut request = self.http.post(&self.url).json(&message);
        if let Some(method) = message["method"].as_str() {
            request = request.header("Mcp-Method", method);
        }
        Events(self.send(request).await, String::new())
    }

    async fn events(&self) -> Events {
        Events(self.send(self.http.get(&self.url)).await, String::new())
    }

    async fn connect(url: &str) -> Self {
        let mut app = Self::new(url, "2025-06-18");
        let params = json!({
            "protocolVersion": app.version,
            "capabilities": {},
            "clientInfo": { "name": "test", "version": "0" },
        });
        let hello = json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": params });
        let mut hello = app.post(hello).await;
        let session = hello.0.headers()["mcp-session-id"].to_str().unwrap();
        app.session = Some(session.to_string());
        assert_eq!(hello.next().await["id"], 0);
        app.post(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
            .await;
        app
    }

    async fn call(&self, method: &str, uri: &str) -> Value {
        let params = json!({ "uri": uri });
        let request = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        self.post(request).await.next().await
    }
}

async fn http_server(ctx: McpContext) -> String {
    http_server_with(ctx, settings()).await
}

async fn http_server_with(ctx: McpContext, settings: StreamSettings) -> String {
    serve(StockWiseMcpServer::new(ctx).streaming(settings)).await
}

async fn serve(server: StockWiseMcpServer) -> String {
    let free = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = free.local_addr().unwrap().port();
    drop(free);
    tokio::spawn(async move { stockwise_mcp::serve_http(server, port).await.unwrap() });
    for _ in 0..200 {
        if tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    format!("http://127.0.0.1:{port}/mcp")
}

#[tokio::test]
async fn over_http_updates_survive_a_reconnect_and_apps_share_one_feed() {
    let dir = TempDir::new();
    let (venue, ctx) = online(&dir, 100).await;
    let url = http_server(ctx).await;
    let one = HttpApp::connect(&url).await;
    let mut events = one.events().await;
    assert!(one.call("resources/subscribe", BOOK).await["error"].is_null());
    events.updated().await;
    let asked = async || {
        let before = venue.requests.load(SeqCst);
        tokio::time::sleep(Duration::from_millis(1000)).await;
        venue.requests.load(SeqCst) - before
    };
    let alone = asked().await;

    let two = HttpApp::connect(&url).await;
    assert!(two.call("resources/subscribe", BOOK).await["error"].is_null());
    let together = asked().await;
    assert!(
        alone > 0 && together * 10 < alone * 17,
        "{alone}, then {together}"
    );

    drop(events);
    venue.price.store(101, SeqCst);
    tokio::time::sleep(Duration::from_millis(200)).await;
    venue.price.store(102, SeqCst);
    let mut events = one.events().await;
    venue.price.store(103, SeqCst);
    events.updated().await;

    one.call("resources/unsubscribe", BOOK).await;
    assert!(!venue.is_quiet().await, "the other app still listens");
    two.call("resources/unsubscribe", BOOK).await;
    assert!(venue.is_quiet().await);
}

#[tokio::test]
async fn over_http_a_dropped_listen_request_stops_the_feed() {
    let dir = TempDir::new();
    let (venue, ctx) = online(&dir, 100).await;
    let app = HttpApp::new(&http_server(ctx).await, "2026-07-28");
    let params = json!({
        "_meta": newer(),
        "notifications": { "resourceSubscriptions": [BOOK] },
    });
    let listen =
        json!({ "jsonrpc": "2.0", "id": 7, "method": "subscriptions/listen", "params": params });
    let mut events = app.post(listen).await;
    events.updated().await;
    venue.price.store(101, SeqCst);
    events.updated().await;
    drop(events);
    drop(app);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        venue.is_quiet().await,
        "still polling for an app that is gone"
    );
}

#[tokio::test]
async fn an_app_that_comes_and_goes_does_not_restart_the_feed_each_time() {
    let dir = TempDir::new();
    let (venue, ctx) = online(&dir, 100).await;
    let gathering = StreamSettings {
        gather: Duration::from_millis(400),
        ..settings()
    };
    let server = StockWiseMcpServer::new(ctx).streaming(gathering);
    let (mut app, _) = App::connect(server).await;
    let other = "stockwise://streams/quotes?symbols=MSFT,NVDA,TSLA";
    for _ in 0..20 {
        for uri in [other, BOOK] {
            assert!(app.subscribe(uri).await["error"].is_null());
            app.request("resources/unsubscribe", json!({ "uri": uri }))
                .await;
        }
    }
    assert!(venue.is_quiet().await);
    assert_eq!(
        venue.requests.load(SeqCst),
        0,
        "it left before anything was asked"
    );

    app.subscribe(QUOTES).await;
    app.follow(QUOTES, |v| v["quotes"][0]["feed"] == "polled")
        .await;
    let (before, began) = (venue.requests.load(SeqCst), std::time::Instant::now());
    for _ in 0..30 {
        app.subscribe(other).await;
        app.request("resources/unsubscribe", json!({ "uri": other }))
            .await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let asked = venue.requests.load(SeqCst) - before;
    // Four symbols, polled every 250 ms at the fastest and started again every 400 ms.
    let rounds = u64::try_from(began.elapsed().as_millis()).unwrap() * 65 / 10_000 + 3;
    assert!(asked <= 4 * rounds, "{asked} requests in {rounds} rounds");

    app.subscribe(other).await;
    let row = |v: &Value| v["quotes"][2]["feed"] == "polled";
    app.follow(other, row).await;
}

#[tokio::test]
async fn over_http_nobody_can_prepare_a_practice_order() {
    let dir = TempDir::new();
    let (venue, ctx) = online(&dir, 100).await;
    let app = HttpApp::connect(&serve(StockWiseMcpServer::new(ctx).staging()).await).await;
    let ask = async |method: &str, params: Value| {
        let request = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        app.post(request).await.next().await
    };
    let tools = ask("tools/list", json!({})).await;
    assert_eq!(tools["result"]["tools"].as_array().unwrap().len(), 20);
    assert!(!tools.to_string().contains("practice"), "{tools}");
    let order = json!({ "side": "buy", "symbol": "AAPL", "qty": "1", "limit": "100" });
    let call = json!({ "name": "stage_practice_order", "arguments": order });
    let refused = ask("tools/call", call).await;
    assert!(!refused["error"].is_null(), "{refused}");
    assert!(!dir.0.join("staged").exists());
    assert_eq!(venue.requests.load(SeqCst), 0);
}

#[tokio::test]
async fn an_app_that_can_only_read_sees_no_order_tools_over_stdio_and_http() {
    let dir = TempDir::new();
    let (_, ctx) = online(&dir, 100).await;
    let server = StockWiseMcpServer::new(ctx).staging().reading_only();
    let http = HttpApp::connect(&serve(server.clone()).await).await;
    let (mut stdio, hello) = App::connect(server).await;
    let about = hello["result"]["instructions"].as_str().unwrap();
    assert!(about.contains("for reading only"), "{about}");
    let order = json!({ "side": "buy", "symbol": "AAPL", "qty": "1", "limit": "100" });
    let place = json!({ "name": "place_paper_order", "arguments": order });
    let stage = json!({ "name": "stage_practice_order", "arguments": order });
    for (method, params) in [
        ("tools/list", json!({})),
        ("tools/call", place),
        ("tools/call", stage),
    ] {
        let over_stdio = stdio.request(method, params.clone()).await;
        let request = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let over_http = http.post(request).await.next().await;
        for answer in [&over_stdio["result"], &over_http["result"]] {
            if method == "tools/call" {
                assert_eq!(answer["isError"], true, "{answer}");
                let said = &answer["structuredContent"];
                assert_eq!(said["code"], "rejected", "{answer}");
                let why = said["message"].as_str().unwrap();
                assert!(why.contains("--read-only"), "{why}");
                continue;
            }
            let tools = answer["tools"].as_array().unwrap();
            assert_eq!(tools.len(), 18);
            assert!(
                tools.iter().any(|tool| tool["name"] == "find_symbol"),
                "find_symbol must be available in --read-only mode: {tools:?}"
            );
            for tool in tools {
                let name = tool["name"].as_str().unwrap();
                assert!(
                    !name.contains("place") && !name.contains("cancel"),
                    "{name}"
                );
                // Nor does a text send the model to a tool that is not there.
                assert!(!tool.to_string().contains("place_paper_order"), "{tool}");
                assert!(!tool.to_string().contains("practice"), "{tool}");
            }
        }
    }
    assert!(!dir.0.join("paper.db").exists() && !dir.0.join("staged").exists());
}

fn idle_soon() -> StreamSettings {
    StreamSettings {
        idle: Duration::from_millis(900),
        ..settings()
    }
}

#[tokio::test]
async fn over_http_a_quiet_subscription_outlives_the_idle_time_of_its_session() {
    let dir = TempDir::new();
    let mut ctx = offline(&dir);
    let limits = Arc::new(Mutex::new(Ok(ctx.risk_limits)));
    let now = Arc::clone(&limits);
    ctx.risk_source = Some(Arc::new(move || now.lock().unwrap().clone()));
    let app = HttpApp::connect(&http_server_with(ctx.clone(), idle_soon()).await).await;
    let mut events = app.events().await;
    assert!(app.call("resources/subscribe", RISK).await["error"].is_null());
    events.updated().await;

    let quiet = tokio::time::Instant::now() + Duration::from_secs(4);
    while let Ok(message) = tokio::time::timeout_at(quiet, events.next()).await {
        assert_eq!(message["method"], "ping", "{message}");
        app.post(json!({ "jsonrpc": "2.0", "id": message["id"], "result": {} }))
            .await;
    }
    let mut armed = ctx.risk_limits;
    armed.kill_switch_armed = true;
    *limits.lock().unwrap() = Ok(armed);
    events.updated().await;
}

#[tokio::test]
async fn over_http_a_session_without_a_sign_of_life_still_ends() {
    let dir = TempDir::new();
    let app = HttpApp::connect(&http_server_with(offline(&dir), idle_soon()).await).await;
    let mut events = app.events().await;
    assert!(app.call("resources/subscribe", RISK).await["error"].is_null());
    let ended = async { while let Ok(Some(_)) = events.0.chunk().await {} };
    let ended = tokio::time::timeout(Duration::from_secs(20), ended).await;
    assert!(ended.is_ok(), "nobody answers and the session goes on");
}

/// Subscribed to the risk limits, with an open stream, and answering no ping. `ask` is what the app does
/// for more than twice as long as a silent app gets. Its updates have to go on.
async fn ignoring_pings(ctx: McpContext, ask: impl AsyncFnOnce(&HttpApp)) {
    let mut ctx = ctx;
    let limits = Arc::new(Mutex::new(Ok(ctx.risk_limits)));
    let now = Arc::clone(&limits);
    ctx.risk_source = Some(Arc::new(move || now.lock().unwrap().clone()));
    let app = HttpApp::connect(&http_server_with(ctx.clone(), idle_soon()).await).await;
    let mut events = app.events().await;
    assert!(app.call("resources/subscribe", RISK).await["error"].is_null());
    events.updated().await;
    ask(&app).await;
    let mut armed = ctx.risk_limits;
    armed.kill_switch_armed = true;
    *limits.lock().unwrap() = Ok(armed);
    events.updated().await;
}

#[tokio::test]
async fn over_http_an_app_that_ignores_pings_and_still_asks_keeps_its_session() {
    let dir = TempDir::new();
    // Any request counts, also one that this server does not know.
    for method in ["resources/read", "prompts/list"] {
        ignoring_pings(offline(&dir), async |app| {
            for _ in 0..16 {
                tokio::time::sleep(Duration::from_millis(300)).await;
                app.call(method, RISK).await;
            }
        })
        .await;
    }
}

#[tokio::test]
async fn over_http_an_app_that_waits_for_a_tool_keeps_its_session() {
    let dir = TempDir::new();
    let (venue, ctx) = online(&dir, 100).await;
    ignoring_pings(ctx, async |app| {
        venue.stuck.store(true, SeqCst);
        let params = json!({ "name": "get_quote", "arguments": { "symbol": "AAPL" } });
        let call = json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": params });
        let mut answer = app.post(call).await;
        tokio::time::sleep(Duration::from_millis(4800)).await;
        venue.stuck.store(false, SeqCst);
        let answer = loop {
            // The server also says that it no longer waits for its pings.
            let message = answer.next().await;
            if message.get("result").is_some() {
                break message;
            }
        };
        assert_eq!(
            answer["result"]["structuredContent"]["last"], "100",
            "{answer}"
        );
    })
    .await;
}
