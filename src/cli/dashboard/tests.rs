use super::*;
use facts::tests::{NOW, config, rows};
use server::{new_key, prepare_browser, router};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const KEY: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

fn folder_of(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("stockwise-dash-{name}-{}", std::process::id()))
}

fn folder(name: &str) -> PathBuf {
    let dir = folder_of(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// An app on `settings` whose feed counts how often it is asked.
fn app(settings: PathBuf, asked: Arc<AtomicUsize>) -> App {
    let fetch: Fetch = Arc::new(move |_, _, _| {
        let asked = Arc::clone(&asked);
        Box::pin(async move {
            asked.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            Ok(rows())
        })
    });
    App {
        fetch,
        look: Arc::new(|_| Box::pin(async {})),
        saved: Arc::new(|_| Vec::new()),
        last_test: PathBuf::from("/nonexistent/last-backtest.json"),
        tested: TestLog::beside(Path::new("/nonexistent/paper.db")),
        paper: PathBuf::from("/nonexistent/paper.db"),
        vault: PathBuf::from("/nonexistent/vault"),
        signals: PathBuf::from("/nonexistent/signals.db"),
        screens_db: PathBuf::from("/nonexistent/screens.db"),
        trades: Ok(PathBuf::from("/nonexistent/holdings")),
        past: Arc::new(|id, now| Box::pin(async move { Ok(share::tests::past(&id, now)) })),
        earn: Arc::new(|_, _, _| Box::pin(async { anyhow::bail!("not asked in this test") })),
        study: Arc::new(|_, _, _, _| Box::pin(async { anyhow::bail!("not asked in this test") })),
        now: || NOW,
        ..App::new(Some(settings), config())
    }
}

fn settings(dir: &Path) -> PathBuf {
    let path = dir.join("stockwise.toml");
    std::fs::write(
        &path,
        "currency = \"INR\"\n[[lots]]\nsymbol = \"TCS.NS\"\nqty = \"20\"\nunit_cost = \"3900\"\n",
    )
    .unwrap();
    path
}

struct Server {
    port: u16,
    asked: Arc<AtomicUsize>,
}

async fn start(name: &str) -> Server {
    let asked = Arc::new(AtomicUsize::new(0));
    let app = Arc::new(app(settings(&folder(name)), Arc::clone(&asked)));
    let listener = server::listen(0).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let routes = router(app, KEY.into(), port);
    tokio::spawn(async move { axum::serve(listener, routes).await });
    Server { port, asked }
}

impl Server {
    /// Status and the whole answer to a request with these header lines.
    async fn send(&self, method: &str, path: &str, headers: &[&str]) -> (u16, String) {
        let mut socket = TcpStream::connect(("127.0.0.1", self.port)).await.unwrap();
        let mut request = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
        if !headers.iter().any(|h| h.starts_with("Host:")) {
            request += &format!("Host: 127.0.0.1:{}\r\n", self.port);
        }
        for header in headers {
            request += &format!("{header}\r\n");
        }
        socket
            .write_all((request + "\r\n").as_bytes())
            .await
            .unwrap();
        let mut answer = String::new();
        socket.read_to_string(&mut answer).await.unwrap();
        (answer[9..12].parse().unwrap(), answer)
    }

    async fn get(&self, rest: &str, headers: &[&str]) -> (u16, String) {
        self.send("GET", &format!("/k/{KEY}{rest}"), headers).await
    }
}

#[tokio::test]
async fn the_page_and_its_parts_are_served() {
    let server = start("served").await;
    let (status, page) = server.get("/", &[]).await;
    assert_eq!(status, 200);
    assert!(
        page.contains("Getting the price of your holding."),
        "{page}"
    );
    let (status, content) = server
        .get("/content", &["Sec-Fetch-Site: same-origin"])
        .await;
    assert_eq!(status, 200);
    assert!(
        page::tests::text(&content).contains("Up ₹386 today, all from TCS.NS."),
        "{content}"
    );
    for (path, kind) in [("/app.css", "text/css"), ("/app.js", "text/javascript")] {
        let (status, body) = server.get(path, &[]).await;
        assert_eq!(status, 200);
        assert!(body.contains(kind));
    }
}

#[tokio::test]
async fn without_the_key_there_is_nothing_here() {
    let server = start("key").await;
    let wrong = KEY.replace('0', "1");
    for path in [
        "/".to_string(),
        "/k/".into(),
        "/app.css".into(),
        format!("/k/{wrong}/"),
        format!("/k/{}/", &KEY[..63]),
        format!("/k/{KEY}"),
        format!("/k/{KEY}/../"),
        format!("/k/{KEY}/other"),
    ] {
        let (status, body) = server.send("GET", &path, &[]).await;
        assert_eq!(status, 404, "{path}");
        assert!(!body.contains(KEY) && !body.contains("TCS"));
    }
}

#[tokio::test]
async fn another_name_for_this_computer_is_refused() {
    let server = start("host").await;
    let port = server.port;
    for host in [
        "evil.example".to_string(),
        format!("evil.example:{port}"),
        "127.0.0.1".into(),
        "127.0.0.1:1".into(),
    ] {
        let (status, _) = server.get("/content", &[&format!("Host: {host}")]).await;
        assert_eq!(status, 403, "{host}");
    }
    let (status, _) = server.get("/", &[&format!("Host: localhost:{port}")]).await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn another_website_can_only_open_the_page_in_a_tab() {
    let server = start("site").await;
    let tab = [
        "Sec-Fetch-Site: cross-site",
        "Sec-Fetch-Mode: navigate",
        "Sec-Fetch-Dest: document",
    ];
    assert_eq!(server.get("/", &tab).await.0, 200, "the forwarding file");
    assert_eq!(server.get("/content", &tab).await.0, 403);
    let frame = [
        "Sec-Fetch-Site: cross-site",
        "Sec-Fetch-Mode: navigate",
        "Sec-Fetch-Dest: iframe",
    ];
    assert_eq!(server.get("/", &frame).await.0, 403);
    for site in ["cross-site", "same-site"] {
        let fetch = [
            format!("Sec-Fetch-Site: {site}"),
            "Sec-Fetch-Mode: no-cors".into(),
        ];
        let fetch: Vec<&str> = fetch.iter().map(String::as_str).collect();
        for path in ["/", "/content", "/app.js"] {
            assert_eq!(server.get(path, &fetch).await.0, 403, "{site} {path}");
        }
    }
}

#[tokio::test]
async fn only_reading_is_possible() {
    let server = start("method").await;
    for method in ["POST", "PUT", "DELETE", "OPTIONS", "HEAD"] {
        let (status, _) = server.send(method, &format!("/k/{KEY}/"), &[]).await;
        assert_eq!(status, 405, "{method}");
    }
}

#[tokio::test]
async fn every_answer_carries_the_same_protection() {
    let server = start("headers").await;
    for path in [format!("/k/{KEY}/"), "/".into()] {
        let (_, answer) = server.send("GET", &path, &[]).await;
        let head = answer.split("\r\n\r\n").next().unwrap().to_lowercase();
        for line in [
            "content-security-policy: default-src 'none';",
            "frame-ancestors 'none'",
            "cache-control: no-store",
            "referrer-policy: no-referrer",
            "x-content-type-options: nosniff",
            "cross-origin-resource-policy: same-origin",
        ] {
            assert!(head.contains(line), "{path}: {line} missing in {head}");
        }
        assert!(!head.contains("access-control-allow"));
    }
}

#[tokio::test]
async fn ten_requests_at_once_ask_the_feed_once() {
    let server = Arc::new(start("once").await);
    let requests: Vec<_> = (0..10)
        .map(|_| {
            let server = Arc::clone(&server);
            tokio::spawn(async move { server.get("/content", &[]).await.0 })
        })
        .collect();
    for request in requests {
        assert_eq!(request.await.unwrap(), 200);
    }
    assert_eq!(server.asked.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_half_written_config_keeps_the_last_good_one() {
    let dir = folder("half");
    let path = settings(&dir);
    let app = app(path.clone(), Arc::default());
    assert!(app.current().await.changes.headline.contains("TCS.NS"));

    std::fs::write(&path, "currency = \"INR\"\n[[lots]]\nsymb").unwrap();
    let view = app.current().await;
    assert!(view.changes.headline.contains("TCS.NS"), "{view:?}");
    assert_eq!(view.attention[0].fact, "stockwise.toml cannot be read.");

    settings(&dir);
    let view = app.current().await;
    assert!(
        view.attention
            .iter()
            .all(|i| !i.fact.contains("stockwise.toml"))
    );
}

#[tokio::test]
async fn a_feed_that_stops_leaves_the_last_prices_marked_as_old() {
    static CLOCK: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(NOW);
    let working = app(settings(&folder("stops")), Arc::default());
    let fetch = Arc::clone(&working.fetch);
    let app = App {
        fetch: Arc::new(move |cfg, ids, now| {
            if now > NOW {
                Box::pin(async { anyhow::bail!("no network") })
            } else {
                fetch(cfg, ids, now)
            }
        }),
        now: || CLOCK.load(Ordering::SeqCst),
        ..working
    };
    assert_eq!(app.current().await.state, facts::State::Ready);
    CLOCK.store(NOW + 600, Ordering::SeqCst);
    let view = app.current().await;
    assert_eq!(view.state, facts::State::Offline);
    assert!(
        view.changes.headline.contains("As of"),
        "{}",
        view.changes.headline
    );
}

/// Puts a made-up sale that the risk gate refused, and a purchase of a coin, in the queue beside `paper`.
pub(super) fn save_proposals(paper: &Path, now: i64) {
    use rust_decimal_macros::dec;
    use stockwise_engine::{Charges, NewProposal, ProposalQueue, RiskRejectReason, RiskVerdict};
    use stockwise_types::{Currency, OrderType, Side};
    let path = stockwise_engine::proposal_queue::path_beside(paper);
    let mut queue = ProposalQueue::open(&path).unwrap();
    let too_large = RiskRejectReason::OrderNotionalExceeded {
        notional: dec!(52412.35),
        limit: dec!(45123),
    };
    let sale = NewProposal {
        strategy: "trend".into(),
        instrument: "KAVPAINT.NS".parse().unwrap(),
        side: Side::Sell,
        qty: dec!(37),
        reference_price: dec!(1416.55),
        currency: Currency::INR,
        order_type: OrderType::Market,
        cost_model: "groww".into(),
        charges: Charges {
            brokerage: dec!(21.01),
            stt: dec!(52.02),
            exchange: dec!(1.53),
            sebi: dec!(0.0524),
            gst: dec!(3.95),
            stamp: dec!(7.86),
            dp: dec!(15.34),
        },
        fees: dec!(101.76),
        exit_fees: dec!(81.11),
        breakeven_price: Some(dec!(1411.6076)),
        risk_verdict: RiskVerdict::Rejected {
            reason: too_large.to_string(),
        },
        rationale: "made up".into(),
        created_ns: now * NS_PER_SEC,
        expires_ns: (now + 86_400) * NS_PER_SEC,
    };
    let coin = NewProposal {
        instrument: "BINANCE:SOLUSDT".parse().unwrap(),
        side: Side::Buy,
        qty: dec!(2.75),
        reference_price: dec!(143.25),
        currency: Currency::try_new("USDT", 8).unwrap(),
        cost_model: "crypto".into(),
        charges: Charges {
            brokerage: dec!(0.3938),
            ..Charges::default()
        },
        fees: dec!(0.3938),
        exit_fees: dec!(0.3938),
        breakeven_price: Some(dec!(143.5364)),
        risk_verdict: RiskVerdict::Allowed,
        ..sale.clone()
    };
    for proposal in [sale, coin] {
        queue.stage(proposal).unwrap();
    }
}

#[tokio::test]
async fn a_proposal_hides_everything_but_its_market_price() {
    let dir = folder("proposals");
    let paper = dir.join("paper.db");
    save_proposals(&paper, NOW);
    let app = App {
        paper,
        ..app(settings(&dir), Arc::default())
    };
    let html = page::content(&app.current().await);
    let (shown, hidden) = (page::tests::text(&html), page::tests::hidden_text(&html));
    // Parts of numbers, so that it does not matter how they are grouped and rounded.
    let own = [
        // The sale: shares, break-even, charges, and the order value and its limit in the verdict.
        " 37 ", "411.6", "101.76", "21.01", "52.02", "1.53", "0.0524", "3.95", "7.86", "15.34",
        "412.35", "123", // The coin: units, break-even, charges.
        " 2.75 ", "143.5", "0.3938",
    ];
    for number in own {
        assert!(shown.contains(number), "{number} is not shown: {shown}");
    }
    let readable: Vec<&str> = own.into_iter().filter(|n| hidden.contains(n)).collect();
    assert!(readable.is_empty(), "still readable: {readable:?}");
    for price in ["@ 1416.55 INR", "@ 143.25 USDT"] {
        assert!(hidden.contains(price), "{price}: {hidden}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn every_run_has_its_own_key() {
    let (one, two) = (new_key().unwrap(), new_key().unwrap());
    assert_eq!(one.len(), 64);
    assert_ne!(one, two);
}

#[test]
fn other_users_cannot_see_the_key_while_the_browser_opens() {
    let dir = folder("door");
    let door = dir.join("inner").join("dashboard-open.html");
    let url = format!("http://127.0.0.1:1/k/{KEY}/");
    let command = prepare_browser(&door, &url).unwrap();
    let line = format!("{command:?}");
    assert!(
        line.contains("dashboard-open.html") && !line.contains(KEY),
        "{line}"
    );
    let html = std::fs::read_to_string(&door).unwrap();
    assert!(html.contains(&format!("content=\"0;url={url}\"")), "{html}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&door).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "{mode:o}");
    }
}

#[tokio::test]
async fn a_reload_without_the_script_brings_prices() {
    let server = start("noscript").await;
    assert!(server.get("/", &[]).await.1.contains("Getting the price"));
    for _ in 0..50 {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        let page = server.get("/", &[]).await.1;
        if page::tests::text(&page).contains("Up ₹386 today") {
            return;
        }
    }
    panic!("no prices after reloading");
}

#[tokio::test]
async fn the_page_does_not_wait_while_prices_are_asked_for() {
    let slow = app(settings(&folder("slow")), Arc::default());
    let app = Arc::new(App {
        fetch: Arc::new(|_, _, _| {
            Box::pin(async {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                Ok(rows())
            })
        }),
        ..slow
    });
    let busy = Arc::clone(&app);
    tokio::spawn(async move { busy.current().await });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let page = tokio::time::timeout(std::time::Duration::from_millis(500), app.at_once());
    assert!(page.await.is_ok(), "the page waited for the network");
}

#[tokio::test]
async fn a_new_holding_while_offline_keeps_the_known_prices() {
    let dir = folder("added");
    let path = settings(&dir);
    let working = app(path.clone(), Arc::default());
    let first = Arc::new(AtomicUsize::new(0));
    let fetch = Arc::clone(&working.fetch);
    let app = App {
        fetch: Arc::new(move |cfg, ids, now| {
            if first.fetch_add(1, Ordering::SeqCst) == 0 {
                fetch(cfg, ids, now)
            } else {
                Box::pin(async { anyhow::bail!("no network") })
            }
        }),
        ..working
    };
    assert!(app.current().await.changes.headline.contains("₹386"));
    let more = std::fs::read_to_string(&path).unwrap()
        + "[[lots]]\nsymbol = \"INFY.NS\"\nqty = \"1\"\nunit_cost = \"1\"\n";
    std::fs::write(&path, more).unwrap();
    let view = app.current().await;
    assert!(
        view.changes.headline.contains("₹386"),
        "{}",
        view.changes.headline
    );
    assert!(
        view.changes.detail.contains("without INFY.NS"),
        "{}",
        view.changes.detail
    );
}

#[tokio::test]
async fn a_taken_port_names_the_option() {
    let first = server::listen(0).await.unwrap();
    let port = first.local_addr().unwrap().port();
    let err = server::listen(port).await.unwrap_err().to_string();
    assert!(
        err.contains("--port") && err.contains(&port.to_string()),
        "{err}"
    );
}

#[tokio::test]
async fn what_the_broker_holds_is_apart_and_asked_for_once_a_minute() {
    static CLOCK: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(NOW);
    let dir = folder("broker");
    let path = settings(&dir);
    let own = std::fs::read_to_string(&path).unwrap();
    let on = "[brokers.openalgo]\nurl = \"http://127.0.0.1:1\"\nholdings = true\n";
    std::fs::write(&path, format!("{own}{on}")).unwrap();
    let asked = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&asked);
    let app = App {
        read: Arc::new(move |_, _| {
            counted.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                let share = broker::Share {
                    id: "ZZTEST.NS".parse().unwrap(),
                    qty: 8.into(),
                    last: Some(100.into()),
                    prev: Some(90.into()),
                    price: Some(("openalgo".into(), NOW * 1_000_000_000)),
                };
                Some(Held {
                    shares: Ok(vec![share]),
                })
            })
        }),
        now: || CLOCK.load(Ordering::SeqCst),
        ..app(path.clone(), Arc::default())
    };
    let view = app.current().await;
    let page = page::tests::text(&page::content(&view));
    // The total of the user's own holdings is that of the other tests.
    assert_eq!(view.changes.headline, "Up ₹386 today, all from TCS.NS.");
    let section = page.split("<section class=\"broker\">").nth(1).unwrap();
    let section = section.split("</section>").next().unwrap();
    for part in ["From OpenAlgo", "ZZTEST.NS", "₹800", "Not saved"] {
        assert!(section.contains(part), "{part}: {section}");
    }
    assert_eq!(page.matches("ZZTEST").count(), 1, "{page}");
    CLOCK.store(NOW + 30, Ordering::SeqCst);
    app.current().await;
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    CLOCK.store(NOW + 90, Ordering::SeqCst);
    app.current().await;
    assert_eq!(asked.load(Ordering::SeqCst), 2);
    // Turned off again, it is gone at once.
    std::fs::write(&path, own).unwrap();
    CLOCK.store(NOW + 200, Ordering::SeqCst);
    let view = app.current().await;
    assert!(view.broker.is_none());
    assert_eq!(asked.load(Ordering::SeqCst), 2);
}

/// Every address that shows something about the user.
const PRIVATE: [&str; 8] = [
    "/",
    "/content",
    "/holdings",
    "/content/holdings",
    "/share?n=1",
    "/content/share?n=1",
    "/holdings?sort=-part&group=0&line=25",
    "/content/holdings?sort=name&group=0&line=10",
];

#[tokio::test]
async fn every_view_opens_and_has_the_same_protection() {
    let server = start("views").await;
    for path in PRIVATE {
        ensure_protected(&server, path, "TCS.NS").await;
    }
}

/// `path` answers with `word` in it, and only to somebody with the key on this computer.
async fn ensure_protected(server: &Server, path: &str, word: &str) {
    let (status, answer) = server.get(path, &[]).await;
    assert_eq!(status, 200, "{path}");
    assert!(answer.contains(word), "{path}: {answer}");
    let head = answer.split("\r\n\r\n").next().unwrap().to_lowercase();
    assert!(head.contains("content-security-policy: default-src 'none';"));
    assert!(head.contains("cache-control: no-store"), "{path}");

    let wrong = format!("/k/{}{path}", KEY.replace('0', "1"));
    for hidden in [wrong, path.to_string()] {
        let (status, answer) = server.send("GET", &hidden, &[]).await;
        assert_eq!(status, 404, "{hidden}");
        assert!(!answer.contains(word), "{hidden}");
    }
    for method in ["POST", "PUT", "DELETE", "OPTIONS", "HEAD"] {
        let path = format!("/k/{KEY}{path}");
        assert_eq!(server.send(method, &path, &[]).await.0, 405, "{path}");
    }
    let host = server.get(path, &["Host: evil.example"]).await;
    assert_eq!(host.0, 403, "{path}");
    for site in ["cross-site", "same-site"] {
        let site = format!("Sec-Fetch-Site: {site}");
        assert_eq!(server.get(path, &[&site]).await.0, 403, "{path} {site}");
    }
}

#[tokio::test]
async fn saved_backtests_have_the_same_protection_and_change_no_file() {
    use crate::cli::run_compare::tests::contents;
    let dir = folder("backtests");
    let log = TestLog::beside(&dir.join("paper.db"));
    backtests_page::tests::three(&log);
    let app = App {
        tested: log.clone(),
        ..app(settings(&dir), Arc::default())
    };
    let listener = server::listen(0).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let routes = router(Arc::new(app), KEY.into(), port);
    tokio::spawn(async move { axum::serve(listener, routes).await });
    let asked = Arc::new(AtomicUsize::new(0));
    let server = Server { port, asked };
    let before = contents(&dir);
    for path in [
        "/backtests",
        "/content/backtests",
        "/backtests?n=1",
        "/content/backtests?n=1",
        "/backtests?n=2&m=3",
        "/content/backtests?n=2&m=3",
    ] {
        ensure_protected(&server, path, ">quick").await;
        let tab = [
            "Sec-Fetch-Site: cross-site",
            "Sec-Fetch-Mode: navigate",
            "Sec-Fetch-Dest: document",
        ];
        assert_eq!(server.get(path, &tab).await.0, 403, "{path}");
    }
    assert_eq!(contents(&dir), before);
    for question in [
        "?",
        "?n=0",
        "?n=4",
        "?n=1&m=4",
        "?n=1&m=1",
        "?n=quick",
        "?n=1&x=1",
        "?n=../tested.jsonl",
    ] {
        for path in ["/backtests", "/content/backtests"] {
            let (status, answer) = server.get(&format!("{path}{question}"), &[]).await;
            assert_eq!(status, 404, "{path}{question}");
            assert!(!answer.contains(">quick"), "{path}{question}");
        }
    }
    // An address never has a name in it.
    let (_, page) = server.get("/backtests", &[]).await;
    for address in page.split("href=\"").skip(1) {
        let address = address.split('"').next().unwrap();
        assert!(
            !address.contains("quick") && !address.contains("TCS"),
            "{address}"
        );
    }
    // A test that was there, and is not now.
    std::fs::remove_file(log.path()).unwrap();
    let (status, answer) = server.get("/backtests?n=1", &[]).await;
    assert_eq!(status, 200);
    assert!(answer.contains("no longer in your list"), "{answer}");
    assert_eq!(server.get("/backtests?n=4", &[]).await.0, 404);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// An app whose paper account has one strategy, `cross`. The prices fail as long as `fails` says so.
fn with_strategy(tag: &str, asked: &Arc<AtomicUsize>, now: fn() -> i64) -> (PathBuf, App) {
    use strategies::tests::{CROSS, Shop, account};
    let dir = account(tag, &[(CROSS, &["TCS.NS"], 20)], 160);
    let counted = Arc::clone(asked);
    let app = App {
        paper: dir.join("paper.db"),
        vault: dir.join("vault"),
        study: Arc::new(move |cfg, account, vault, now| {
            counted.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                strategies::study(&Shop, &cfg, &account, &vault, now * NS_PER_SEC).await
            })
        }),
        now,
        ..app(settings(&dir), Arc::default())
    };
    (dir, app)
}

const STUDY_NOW: i64 = strategies::tests::END / NS_PER_SEC;

#[tokio::test]
async fn paper_strategies_have_the_same_protection_and_change_no_file() {
    use crate::cli::run_compare::tests::contents;
    let asked = Arc::new(AtomicUsize::new(0));
    let (dir, app) = with_strategy("served", &asked, || STUDY_NOW);
    let listener = server::listen(0).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let routes = router(Arc::new(app), KEY.into(), port);
    tokio::spawn(async move { axum::serve(listener, routes).await });
    let server = Server {
        port,
        asked: Arc::clone(&asked),
    };
    let before = contents(&dir);
    for path in [
        "/paper",
        "/content/paper",
        "/paper?n=1",
        "/content/paper?n=1",
    ] {
        ensure_protected(&server, path, ">cross").await;
        let tab = [
            "Sec-Fetch-Site: cross-site",
            "Sec-Fetch-Mode: navigate",
            "Sec-Fetch-Dest: document",
        ];
        assert_eq!(server.get(path, &tab).await.0, 403, "{path}");
    }
    for _ in 0..100 {
        let (_, page) = server.get("/content/paper?n=1", &[]).await;
        if !page.contains("data-waiting") {
            assert!(page.contains("Both made"), "{page}");
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(asked.load(Ordering::SeqCst), 1, "ten requests ask once");
    assert_eq!(contents(&dir), before);
    for question in [
        "?",
        "?n=",
        "?n=0",
        "?n=2",
        "?n=cross",
        "?n=1&n=1",
        "?x=1",
        "?n=../paper.db",
    ] {
        for path in ["/paper", "/content/paper"] {
            let (status, answer) = server.get(&format!("{path}{question}"), &[]).await;
            assert_eq!(status, 404, "{path}{question}");
            assert!(!answer.contains(">cross"), "{path}{question}");
        }
    }
    // An address never has a name in it.
    let (_, page) = server.get("/paper", &[]).await;
    for address in page.split("href=\"").skip(1) {
        assert!(!address.split('"').next().unwrap().contains("cross"));
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn strategies_are_worked_out_again_after_a_start_and_a_lost_one_is_told() {
    static CLOCK: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(STUDY_NOW);
    let asked = Arc::new(AtomicUsize::new(0));
    let (dir, app) = with_strategy("again", &asked, || CLOCK.load(Ordering::SeqCst));
    let app = Arc::new(app);
    let see = async || {
        let desk = app.desk().await;
        app.studied(&desk).await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let desk = app.desk().await;
        (
            desk.as_ref().as_ref().unwrap().clone(),
            app.studied(&desk).await,
        )
    };
    let (desk, (studied, _)) = see().await;
    assert!(matches!(studied, Later::Known(_)));
    assert_eq!(desk.strategies[0].number, 1);
    CLOCK.fetch_add(600, Ordering::SeqCst);
    see().await;
    assert_eq!(
        asked.load(Ordering::SeqCst),
        1,
        "nothing happened meanwhile"
    );
    // Another start of the same strategy.
    let history = dir.join("run-history");
    let first = std::fs::read_dir(&history)
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    let text = std::fs::read_to_string(first.path()).unwrap();
    let start = text.lines().next().unwrap();
    std::fs::write(history.join("9-9.jsonl"), format!("{start}\n")).unwrap();
    CLOCK.fetch_add(DESK_SECS, Ordering::SeqCst);
    let (desk, _) = see().await;
    assert_eq!(desk.strategies[0].starts, 2);
    assert_eq!(asked.load(Ordering::SeqCst), 2);
    // The account was removed.
    std::fs::remove_dir_all(&history).unwrap();
    std::fs::remove_file(dir.join("paper.db")).unwrap();
    CLOCK.fetch_add(DESK_SECS, Ordering::SeqCst);
    let (desk, _) = see().await;
    assert!(desk.strategies.is_empty());
    assert!(app.knows_strategy(1) && !app.knows_strategy(2));
    assert!(strategies_page::gone(&app.current().await).contains("no longer in your"));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Only the forwarding file opens a tab from outside, and it opens the first page.
#[tokio::test]
async fn another_website_cannot_open_an_inner_view() {
    let server = start("inner").await;
    let tab = [
        "Sec-Fetch-Site: cross-site",
        "Sec-Fetch-Mode: navigate",
        "Sec-Fetch-Dest: document",
    ];
    for path in PRIVATE.iter().filter(|path| **path != "/") {
        assert_eq!(server.get(path, &tab).await.0, 403, "{path}");
    }
}

#[tokio::test]
async fn only_known_questions_are_answered() {
    let server = start("questions").await;
    for question in [
        "",
        "?",
        "?n=",
        "?n=0",
        "?n=2",
        "?n=-1",
        "?n=99999999999999999999999",
        "?n=1&n=1",
        "?n=1&",
        "?n=1&period=2y",
        "?n=1&period=",
        "?n=1&rule=x",
        "?n=1&other=1",
        "?n=%31",
        "?n=TCS.NS",
        "?n=../../etc/passwd",
        "?n=1%00",
    ] {
        for path in ["/share", "/content/share"] {
            let (status, answer) = server.get(&format!("{path}{question}"), &[]).await;
            assert_eq!(status, 404, "{path}{question}");
            assert!(!answer.contains("TCS"), "{path}{question}");
        }
    }
    for question in ["?n=1", "?n=1&period=5y", "?n=1&period=1m&rule=1"] {
        let (status, _) = server.get(&format!("/share{question}"), &[]).await;
        assert_eq!(status, 200, "{question}");
    }
    for question in [
        "?",
        "?sort=",
        "?sort=x",
        "?sort=--part",
        "?sort=part&sort=part",
        "?group=x",
        "?group=99999",
        "?line=4",
        "?line=51",
        "?line=0",
        "?line=25&",
        "?group=Long%20term",
    ] {
        for path in ["/holdings", "/content/holdings"] {
            let (status, _) = server.get(&format!("{path}{question}"), &[]).await;
            assert_eq!(status, 404, "{path}{question}");
        }
    }
    let known = server.get("/holdings?sort=-gain&group=0&line=20", &[]);
    assert_eq!(known.await.0, 200);
    for path in [
        "/holdings?n=1",
        "/content?x",
        "/?x=1",
        "/share/1",
        "/content/",
    ] {
        assert_eq!(server.get(path, &[]).await.0, 404, "{path}");
    }
}

/// Browsers keep addresses, and some send them to other computers.
#[tokio::test]
async fn no_address_names_a_share() {
    let server = start("names").await;
    for path in PRIVATE {
        let (_, answer) = server.get(path, &[]).await;
        for address in answer.split("href=\"").skip(1) {
            let address = address.split('"').next().unwrap();
            assert!(!address.contains("TCS"), "{path}: {address}");
        }
    }
    let (_, page) = server.get("/share?n=1", &[]).await;
    assert!(page.contains("<title>StockWise</title>"), "{page}");
}

#[tokio::test]
async fn a_share_does_not_wait_for_older_prices_and_asks_for_them_once() {
    let asked = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&asked);
    let app = Arc::new(App {
        past: Arc::new(move |id, now| {
            counted.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                Ok(share::tests::past(&id, now))
            })
        }),
        ..app(settings(&folder("past")), Arc::default())
    });
    let view = app.current().await;
    let wanted = Asked {
        number: 1,
        ..Asked::default()
    };
    for _ in 0..5 {
        let story = tokio::time::timeout(
            std::time::Duration::from_millis(150),
            app.story(wanted, &view),
        );
        let story = story.await.expect("the page waited").unwrap();
        assert!(story.waiting && story.chart.is_none());
        let html = share_page::share(&view, &story);
        assert!(html.contains("Getting older prices") && html.contains("data-waiting"));
    }
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    let story = app.story(wanted, &view).await.unwrap();
    assert!(!story.waiting && story.chart.is_some());
    assert_eq!(asked.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_source_that_fails_is_named_and_asked_again_after_a_minute() {
    static CLOCK: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(NOW);
    let app = Arc::new(App {
        past: Arc::new(|id, now| {
            Box::pin(async move {
                anyhow::ensure!(now > NOW, "no network <here>");
                Ok(share::tests::past(&id, now))
            })
        }),
        now: || CLOCK.load(Ordering::SeqCst),
        ..app(settings(&folder("fails")), Arc::default())
    });
    let wanted = Asked {
        number: 1,
        ..Asked::default()
    };
    let view = app.current().await;
    let see = async || {
        let _ = app.story(wanted, &view).await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        app.story(wanted, &view).await.unwrap()
    };
    let story = see().await;
    assert!(
        story.missing[0].contains("no network"),
        "{:?}",
        story.missing
    );
    assert!(share_page::share(&view, &story).contains("no network &lt;here&gt;"));
    CLOCK.store(NOW + 30, Ordering::SeqCst);
    assert!(see().await.chart.is_none(), "asked again too soon");
    CLOCK.store(NOW + 61, Ordering::SeqCst);
    let story = see().await;
    assert!(
        story.chart.is_some() && story.missing.is_empty(),
        "{:?}",
        story.missing
    );
}

/// The numbers in addresses stay with their shares when the settings change.
#[tokio::test]
async fn a_share_keeps_its_number() {
    let dir = folder("numbers");
    let path = settings(&dir);
    let app = app(path.clone(), Arc::default());
    let numbers = |view: &View| -> Vec<(String, usize)> {
        view.shares
            .iter()
            .map(|s| (s.symbol.clone(), s.number))
            .collect()
    };
    assert_eq!(numbers(&app.current().await), [("TCS.NS".to_string(), 1)]);
    let own = std::fs::read_to_string(&path).unwrap();
    let (head, lot) = own.split_once("[[lots]]").unwrap();
    let first = "[[lots]]\nsymbol = \"AAPL\"\nqty = \"1\"\nunit_cost = \"1\"\n";
    std::fs::write(&path, format!("{head}{first}[[lots]]{lot}")).unwrap();
    let after = numbers(&app.current().await);
    assert_eq!(after, [("AAPL".to_string(), 2), ("TCS.NS".to_string(), 1)]);
}

/// Otherwise the open page would say that StockWise has stopped.
#[tokio::test]
async fn a_share_that_is_gone_is_told_and_keeps_its_number() {
    let server = start("gone").await;
    assert_eq!(server.get("/share?n=1", &[]).await.0, 200);
    let path = folder_of("gone").join("stockwise.toml");
    std::fs::write(&path, "currency = \"INR\"\n").unwrap();
    for path in ["/share?n=1", "/content/share?n=1"] {
        let (status, page) = server.get(path, &[]).await;
        assert_eq!(status, 200, "{path}");
        assert!(page.contains("no longer in your holdings"), "{page}");
    }
    assert_eq!(server.get("/share?n=2", &[]).await.0, 404);
}

#[tokio::test]
async fn a_share_that_the_source_does_not_know_is_told_in_words() {
    let app = Arc::new(App {
        past: Arc::new(|_, _| {
            Box::pin(async {
                Err(stockwise_venues::VenueError::NotFound("404 {json}".into()).into())
            })
        }),
        ..app(settings(&folder("unknown")), Arc::default())
    });
    let view = app.current().await;
    let wanted = Asked {
        number: 1,
        ..Asked::default()
    };
    let _ = app.story(wanted, &view).await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let story = app.story(wanted, &view).await.unwrap();
    let html = share_page::share(&view, &story);
    assert!(html.contains("it does not know this share") && !html.contains("json"));
}

/// Otherwise the page would say "Getting older prices" for an hour.
#[tokio::test]
async fn a_request_that_got_lost_is_made_again() {
    static CLOCK: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(NOW);
    let app = Arc::new(App {
        past: Arc::new(|id, now| {
            Box::pin(async move {
                assert!(now > NOW, "made up, to end without an answer");
                Ok(share::tests::past(&id, now))
            })
        }),
        now: || CLOCK.load(Ordering::SeqCst),
        ..app(settings(&folder("lost")), Arc::default())
    });
    let view = app.current().await;
    let wanted = Asked {
        number: 1,
        ..Asked::default()
    };
    let see = async || {
        let _ = app.story(wanted, &view).await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        app.story(wanted, &view).await.unwrap()
    };
    assert!(see().await.waiting);
    CLOCK.store(NOW + 61, Ordering::SeqCst);
    assert!(see().await.chart.is_some());
}

fn with_trades(dir: &Path) -> PathBuf {
    let folder = dir.join("holdings");
    std::fs::create_dir_all(&folder).unwrap();
    let file = serde_json::json!({"format": 1, "broker": "groww", "trades": [{
        "id": "1", "date": "2026-01-05", "time": null, "side": "buy", "isin": "INE000A00001",
        "symbol": "TCS.NS", "name": "Made up", "exchange": "NSE", "quantity": "20", "price": "1000",
        "value": "20000", "currency": "INR", "charges": null,
    }]});
    std::fs::write(folder.join("groww-trades.json"), file.to_string()).unwrap();
    folder
}

#[tokio::test]
async fn what_the_trades_earned_is_worked_out_once_behind_the_page() {
    static CLOCK: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(NOW);
    let dir = folder("earned");
    let asked = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&asked);
    let app = Arc::new(App {
        trades: Ok(with_trades(&dir)),
        earn: Arc::new(move |_, _, now| {
            counted.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                anyhow::ensure!(now != NOW, "no <network>");
                Ok(list::tests::report())
            })
        }),
        now: || CLOCK.load(Ordering::SeqCst),
        ..app(settings(&dir), Arc::default())
    });
    let view = app.current().await;
    let see = async || list_page::holdings(&view, list::Listed::default(), &app.earned().await);
    for _ in 0..5 {
        let html = see().await;
        assert!(
            html.contains("data-waiting") && html.contains("being worked out"),
            "{html}"
        );
    }
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    let html = see().await;
    assert!(
        html.contains("no &lt;network&gt;") && !html.contains("data-waiting"),
        "{html}"
    );
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    CLOCK.store(NOW + 61, Ordering::SeqCst);
    see().await;
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    let html = see().await;
    assert!(html.contains("So far your shares in India made"), "{html}");
    assert_eq!(asked.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn without_trades_no_price_is_asked_for() {
    let app = Arc::new(App {
        earn: Arc::new(|_, _, _| panic!("there is nothing to work out")),
        ..app(settings(&folder("no-trades")), Arc::default())
    });
    let view = app.current().await;
    let html = list_page::holdings(&view, list::Listed::default(), &app.earned().await);
    assert!(
        html.contains("stockwise holdings trades orders.xlsx"),
        "{html}"
    );
}

#[tokio::test]
async fn a_stale_past_response_does_not_overwrite_a_newer_one() {
    use stockwise_types::Price;
    static CLOCK: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(NOW);
    let app = Arc::new(app(settings(&folder("race")), Arc::default()));
    let id: InstrumentId = "TCS.NS".parse().unwrap();
    let older = share::tests::past(&id, NOW);
    let mut newer = share::tests::past(&id, NOW);
    let marker = Price::try_new(rust_decimal_macros::dec!(9999)).unwrap();
    newer.bars.last_mut().unwrap().close = marker;
    let (old_started, stale_gate) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let old_started_tx = Arc::clone(&old_started);
    let stale_gate_wait = Arc::clone(&stale_gate);
    let older_clone = older.clone();
    let newer_clone = newer.clone();
    let app = Arc::new(App {
        past: Arc::new(move |_, now| {
            let old_started_tx = Arc::clone(&old_started_tx);
            let stale_gate_wait = Arc::clone(&stale_gate_wait);
            let older_clone = older_clone.clone();
            let newer_clone = newer_clone.clone();
            Box::pin(async move {
                if now == NOW {
                    old_started_tx.notify_one();
                    stale_gate_wait.notified().await;
                    Ok(older_clone)
                } else {
                    Ok(newer_clone)
                }
            })
        }),
        now: || CLOCK.load(Ordering::SeqCst),
        ..Arc::try_unwrap(app).ok().unwrap()
    });
    let view = app.current().await;
    let wanted = Asked {
        number: 1,
        ..Asked::default()
    };
    {
        let mut pasts = app.pasts.lock().await;
        pasts.next_turn = 1;
        let entry = pasts.entries.entry(id.clone()).or_default();
        entry.asked_at = NOW;
        entry.latest_turn = 1;
    }
    let app_old = Arc::clone(&app);
    let id_old = id.clone();
    let old_task = tokio::spawn(async move { app_old.ask_past(id_old, NOW, 1).await });
    old_started.notified().await;

    // Newer request starts and finishes while older is still waiting.
    let later = NOW + PAST_SECS + 1;
    CLOCK.store(later, Ordering::SeqCst);
    {
        let mut pasts = app.pasts.lock().await;
        pasts.next_turn = 2;
        let entry = pasts.entries.entry(id.clone()).or_default();
        entry.asked_at = later;
        entry.latest_turn = 2;
    }
    app.ask_past(id.clone(), later, 2).await;

    // Now release the older response; it must not overwrite `newer`.
    stale_gate.notify_one();
    old_task.await.unwrap();
    let story = app.story(wanted, &view).await.unwrap();
    let closes: Vec<_> = story
        .chart
        .unwrap()
        .points
        .iter()
        .map(|p| p.close)
        .collect();
    assert!(
        closes.contains(&rust_decimal_macros::dec!(9999)),
        "{closes:?}"
    );
}

#[tokio::test]
async fn a_failed_refresh_keeps_cached_past_and_surfaces_the_error() {
    static CLOCK: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(NOW);
    let app = Arc::new(App {
        past: Arc::new(|id, now| {
            Box::pin(async move {
                if now == NOW + PAST_SECS + 1 {
                    anyhow::bail!("rate limited");
                }
                Ok(share::tests::past(&id, now))
            })
        }),
        now: || CLOCK.load(Ordering::SeqCst),
        ..app(settings(&folder("refresh_err")), Arc::default())
    });
    let view = app.current().await;
    let wanted = Asked {
        number: 1,
        ..Asked::default()
    };
    let see = async || {
        let _ = app.story(wanted, &view).await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        app.story(wanted, &view).await.unwrap()
    };
    let first = see().await;
    assert!(first.chart.is_some() && first.missing.is_empty());

    CLOCK.store(NOW + PAST_SECS + 1, Ordering::SeqCst);
    let failed = see().await;
    assert!(failed.chart.is_some(), "cached chart should remain");
    assert!(
        failed.missing.iter().any(|m| m.contains("rate limited")),
        "{:?}",
        failed.missing
    );
    let html = share_page::share(&view, &failed);
    assert!(html.contains("rate limited"), "{html}");

    CLOCK.store(NOW + PAST_SECS + 1 + PAST_RETRY_SECS + 1, Ordering::SeqCst);
    let recovered = see().await;
    assert!(recovered.chart.is_some() && recovered.missing.is_empty());
}

#[tokio::test]
async fn a_trades_folder_error_is_reported_in_the_story() {
    let app = Arc::new(App {
        trades: Err("cannot find your settings folder".into()),
        ..app(settings(&folder("trades_err")), Arc::default())
    });
    let view = app.current().await;
    let wanted = Asked {
        number: 1,
        ..Asked::default()
    };
    let story = app.story(wanted, &view).await.unwrap();
    assert!(
        story
            .missing
            .iter()
            .any(|m| m.contains("cannot find your settings folder")),
        "{:?}",
        story.missing
    );
}

#[tokio::test]
async fn what_was_earned_stays_when_it_cannot_be_worked_out_again() {
    static CLOCK: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(NOW);
    let dir = folder("earned-again");
    let app = Arc::new(App {
        trades: Ok(with_trades(&dir)),
        earn: Arc::new(|_, _, now| {
            Box::pin(async move {
                anyhow::ensure!(now != NOW + PAST_SECS + 1, "rate <limited>");
                Ok(list::tests::report())
            })
        }),
        now: || CLOCK.load(Ordering::SeqCst),
        ..app(settings(&dir), Arc::default())
    });
    let view = app.current().await;
    let see = async || {
        app.earned().await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        list_page::holdings(&view, list::Listed::default(), &app.earned().await)
    };
    let (made, why) = ("So far your shares in India made", "rate &lt;limited&gt;");
    let html = see().await;
    assert!(html.contains(made) && !html.contains(why), "{html}");
    CLOCK.store(NOW + PAST_SECS + 1, Ordering::SeqCst);
    let html = see().await;
    assert!(html.contains(made) && html.contains(why), "{html}");
    CLOCK.store(NOW + PAST_SECS + PAST_RETRY_SECS + 2, Ordering::SeqCst);
    let html = see().await;
    assert!(html.contains(made) && !html.contains(why), "{html}");
}

#[tokio::test]
async fn the_list_says_why_the_trades_folder_is_not_found() {
    let app = Arc::new(App {
        trades: Err("cannot find your settings folder".into()),
        earn: Arc::new(|_, _, _| panic!("there is nothing to work out")),
        ..app(settings(&folder("no-folder")), Arc::default())
    });
    let view = app.current().await;
    let html = list_page::holdings(&view, list::Listed::default(), &app.earned().await);
    assert!(html.contains("cannot find your settings folder"), "{html}");
}
