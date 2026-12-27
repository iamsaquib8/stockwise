use super::*;
use facts::tests::{NOW, config, rows};
use server::{new_key, prepare_browser, router};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const KEY: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("stockwise-dash-{name}-{}", std::process::id()));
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
        paper: PathBuf::from("/nonexistent/paper.db"),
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
        content.contains("Up ₹386 today, all from TCS.NS."),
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
        if server.get("/", &[]).await.1.contains("Up ₹386 today") {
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
    let page = page::content(&view);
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
