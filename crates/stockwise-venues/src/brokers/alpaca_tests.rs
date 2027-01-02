//! The practice account against a fake broker on localhost. Nothing here reaches Alpaca.

use super::*;
use rust_decimal_macros::dec;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use stockwise_types::Price;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

type Answer = (u16, String, String);

/// Answers `METHOD path` with a status, extra header lines and a body, and keeps what it was asked.
struct Fake {
    url: String,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Fake {
    async fn start(answer: impl Fn(&str, usize) -> Answer + Send + Sync + 'static) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = Vec::new();
                let mut buf = [0_u8; 4096];
                loop {
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    request.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&request).to_lowercase();
                    let length = text
                        .split("content-length: ")
                        .nth(1)
                        .and_then(|rest| rest.split("\r\n").next()?.parse::<usize>().ok());
                    let whole = text
                        .split_once("\r\n\r\n")
                        .is_some_and(|(_, body)| body.len() >= length.unwrap_or(0));
                    if n == 0 || whole {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&request).into_owned();
                let line = request.lines().next().unwrap_or_default();
                let asked = line.trim_end_matches(" HTTP/1.1").to_string();
                let nth = {
                    let mut log = log.lock().unwrap();
                    log.push(request.clone());
                    log.len() - 1
                };
                let (status, headers, body) = answer(&asked, nth);
                if status == 0 {
                    continue;
                }
                let reply = format!(
                    "HTTP/1.1 {status} X\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        Self { url, seen }
    }

    fn requests(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    fn account(&self) -> AlpacaVenue {
        let mut venue = AlpacaVenue::new(keys("PKTEST")).unwrap();
        venue.base_url.clone_from(&self.url);
        venue
    }
}

fn keys(id: &str) -> AlpacaCredentials {
    AlpacaCredentials {
        api_key: Secret::new(id),
        api_secret: Secret::new("not-a-real-secret"),
    }
}

fn ok(body: Value) -> Answer {
    (200, String::new(), body.to_string())
}

fn money() -> Value {
    json!({
        "currency": "USD", "status": "ACTIVE", "cash": "5000", "equity": "6900",
        "last_equity": "7000.50", "trading_blocked": false, "account_blocked": false,
        "trade_suspended_by_user": false, "intraday_adjustments": "0",
    })
}

fn holding() -> Value {
    json!({
        "symbol": "AAPL", "asset_class": "us_equity", "qty": "10", "side": "long",
        "avg_entry_price": "180", "current_price": "190", "qty_available": "8",
    })
}

fn order() -> Value {
    json!({
        "id": "o1", "symbol": "MSFT", "asset_class": "us_equity", "side": "buy", "type": "limit",
        "qty": "5", "filled_qty": "2", "limit_price": "400", "legs": null,
    })
}

/// A broker with one account, which `change` can spoil.
async fn account(change: impl Fn(&mut Value, &mut Value, &mut Value)) -> Fake {
    let (mut money, mut holdings, mut orders) = (money(), json!([holding()]), json!([order()]));
    change(&mut money, &mut holdings, &mut orders);
    Fake::start(move |asked, _| match asked {
        "GET /v2/account" => ok(money.clone()),
        "GET /v2/positions" => ok(holdings.clone()),
        "GET /v2/orders?status=open&nested=false&limit=500" => ok(orders.clone()),
        other => panic!("asked for {other}"),
    })
    .await
}

#[tokio::test]
async fn the_whole_account_is_read() {
    let fake = account(|_, _, _| {}).await;
    let state = fake.account().account().await.unwrap();
    assert_eq!((state.cash, state.equity), (dec!(5000), dec!(6900)));
    assert_eq!(state.today(), dec!(-100.50));
    let held = &state.holdings[0];
    assert_eq!(held.position.instrument, "AAPL".parse().unwrap());
    assert_eq!(held.position.net_qty(), dec!(10));
    assert_eq!(held.price, Price::try_new(dec!(190)).unwrap());
    assert_eq!(held.available, Some(dec!(8)));
    assert_eq!(state.moved, Some(dec!(0)));
    let open = &state.open_orders[0];
    assert_eq!((open.side, open.remaining), (Side::Buy, dec!(3)));
    assert_eq!(open.price, Some(Price::try_new(dec!(400)).unwrap()));
}

#[tokio::test]
async fn an_account_that_is_not_fully_known_is_an_error() {
    type Change = fn(&mut Value, &mut Value, &mut Value);
    let spoiled: [(&str, Change); 25] = [
        ("no cash", |m, _, _| m["cash"] = Value::Null),
        ("no value", |m, _, _| m["equity"] = json!("lots")),
        ("no last value", |m, _, _| m["last_equity"] = Value::Null),
        ("a new account", |m, _, _| m["last_equity"] = json!("0")),
        ("other currency", |m, _, _| m["currency"] = json!("EUR")),
        ("no currency", |m, _, _| m["currency"] = Value::Null),
        ("blocked", |m, _, _| m["trading_blocked"] = json!(true)),
        ("not said", |m, _, _| m["account_blocked"] = Value::Null),
        ("inactive", |m, _, _| m["status"] = json!("ONBOARDING")),
        ("odd money", |m, _, _| {
            m["intraday_adjustments"] = json!("some");
        }),
        ("no side", |_, h, _| h[0]["side"] = Value::Null),
        ("odd side", |_, h, _| h[0]["side"] = json!("both")),
        ("sold short", |_, h, _| h[0]["side"] = json!("short")),
        ("odd number free", |_, h, _| {
            h[0]["qty_available"] = json!("few")
        }),
        ("no list", |_, h, _| *h = json!({ "message": "busy" })),
        ("no price", |_, h, _| h[0]["current_price"] = Value::Null),
        ("an option", |_, h, _| {
            h[0]["asset_class"] = json!("us_option")
        }),
        ("no class", |_, h, _| h[0]["asset_class"] = Value::Null),
        ("orders are no list", |_, _, o| *o = json!("none")),
        ("a coin order", |_, _, o| {
            o[0]["asset_class"] = json!("crypto")
        }),
        ("order without size", |_, _, o| o[0]["qty"] = Value::Null),
        ("order without side", |_, _, o| o[0]["side"] = Value::Null),
        ("order without limit", |_, _, o| {
            o[0]["limit_price"] = Value::Null
        }),
        ("order with parts", |_, _, o| {
            o[0]["legs"] = json!([order()])
        }),
        ("a full page", |_, _, o| {
            *o = json!(vec![order(); MAX_ORDERS])
        }),
    ];
    for (name, change) in spoiled {
        let fake = account(change).await;
        let state = fake.account().account().await;
        assert!(state.is_err(), "{name}: {state:?}");
    }
    for status in [301, 401, 403, 404, 429, 500, 503] {
        let fake = Fake::start(move |asked, _| match asked {
            "GET /v2/positions" => (status, String::new(), "[]".into()),
            "GET /v2/account" => ok(money()),
            _ => ok(json!([])),
        })
        .await;
        assert!(fake.account().account().await.is_err(), "{status}");
    }
}

#[tokio::test]
async fn orders_that_change_while_the_account_is_read_are_read_again() {
    let steady_after = |n: usize| {
        Fake::start(move |asked, nth| match asked {
            "GET /v2/account" => ok(money()),
            "GET /v2/positions" => ok(json!([])),
            _ => {
                let mut order = order();
                order["filled_qty"] = json!(nth.min(n).min(5).to_string());
                order["qty"] = json!("9");
                ok(json!([order]))
            }
        })
    };
    let fake = steady_after(3).await;
    assert!(fake.account().account().await.is_ok());
    assert_eq!(fake.requests(), 10, "a second round");
    let restless = Fake::start(|asked, nth| match asked {
        "GET /v2/account" => ok(money()),
        "GET /v2/positions" => ok(json!([])),
        _ => {
            let mut order = order();
            order["id"] = json!(nth.to_string());
            ok(json!([order]))
        }
    })
    .await;
    assert!(restless.account().account().await.is_err());
}

/// The last shares are sold after the holdings were read. No open order ever shows it.
#[tokio::test]
async fn a_trade_while_the_account_is_read_is_seen() {
    let fake = Fake::start(|asked, nth| match asked {
        "GET /v2/account" => {
            let mut money = money();
            money["cash"] = json!(if nth < 3 { "5000" } else { "6900" });
            ok(money)
        }
        "GET /v2/positions" if nth < 3 => ok(json!([holding()])),
        "GET /v2/positions" => ok(json!([])),
        _ => ok(json!([])),
    })
    .await;
    let state = fake.account().account().await.unwrap();
    assert_eq!((state.cash, state.holdings.len()), (dec!(6900), 0));
}

fn buy() -> OrderIntent {
    OrderIntent::Submit {
        client_order_id: "stockwise-abc".into(),
        instrument: "AAPL".parse().unwrap(),
        side: Side::Buy,
        qty: Qty::new(dec!(10)),
        order_type: OrderType::Limit {
            price: Price::try_new(dec!(191.5)).unwrap(),
        },
        tif: TimeInForce::Day,
    }
}

fn accepted() -> Value {
    json!({
        "id": "b1", "client_order_id": "stockwise-abc", "symbol": "AAPL", "side": "buy",
        "qty": "10", "type": "limit", "limit_price": "191.50", "time_in_force": "day",
        "status": "accepted",
    })
}

#[tokio::test]
async fn an_order_is_sent_once_and_the_answer_must_be_about_it() {
    let fake = Fake::start(|_, _| ok(accepted())).await;
    let answer = fake.account().submit(&buy()).await.unwrap();
    assert!(matches!(answer, ExecutionEvent::Accepted { .. }));
    let seen = fake.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].starts_with("POST /v2/orders "));
    let body: Value = serde_json::from_str(seen[0].split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(
        body,
        json!({
            "symbol": "AAPL", "qty": "10", "side": "buy", "type": "limit", "limit_price": "191.5",
            "time_in_force": "day", "client_order_id": "stockwise-abc",
        })
    );

    for (key, value) in [
        ("client_order_id", json!("stockwise-xyz")),
        ("symbol", json!("MSFT")),
        ("side", json!("sell")),
        ("qty", json!("100")),
        ("qty", Value::Null),
        ("limit_price", json!("192")),
        ("limit_price", Value::Null),
        ("type", json!("market")),
        ("type", Value::Null),
        ("time_in_force", json!("gtc")),
        ("stop_price", json!("150")),
        ("stop_price", json!("invalid")),
    ] {
        let mut other = accepted();
        other[key] = value;
        let fake = Fake::start(move |_, _| ok(other.clone())).await;
        let answer = fake.account().submit(&buy()).await;
        assert!(
            matches!(answer, Err(VenueError::Parse(_))),
            "{key}: {answer:?}"
        );
    }
}

#[tokio::test]
async fn only_a_clear_no_counts_as_refused() {
    let cases = [
        (400, "bad", false),
        (401, "", false),
        (403, "insufficient buying power", true),
        (422, "qty must be > 0", true),
        (422, "client_order_id must be unique", false),
        (422, "Duplicate order", false),
        (403, "this order already exists", false),
        (409, "client_order_id must be unique", false),
        (409, "", false),
        (404, "", false),
        (408, "", false),
        (429, "", false),
        (500, "", false),
        (502, "", false),
        (0, "the connection closes without an answer", false),
        (200, "not json", false),
    ];
    for (status, body, refused) in cases {
        let fake = Fake::start(move |_, _| (status, String::new(), body.into())).await;
        let answer = fake.account().submit(&buy()).await.unwrap_err();
        let clear = matches!(answer, VenueError::Rejected { .. });
        assert_eq!(clear, refused, "{status} {body}: {answer}");
        if status == 403 {
            assert!(answer.to_string().contains(body), "{answer}");
        }
        assert_eq!(fake.requests(), 1, "{status}: sent again");
    }
}

#[tokio::test]
async fn a_redirect_is_never_followed() {
    let elsewhere = Fake::start(|_, _| ok(accepted())).await;
    for status in [301, 302, 303, 307, 308] {
        let to = format!("location: {}/v2/orders\r\n", elsewhere.url);
        let fake = Fake::start(move |_, _| (status, to.clone(), String::new())).await;
        let answer = fake.account().submit(&buy()).await.unwrap_err();
        assert!(
            !matches!(answer, VenueError::Rejected { .. }),
            "nobody knows what became of it: {answer}"
        );
        assert!(fake.account().account().await.is_err());
    }
    assert_eq!(elsewhere.requests(), 0, "no order and no key went there");
}

#[test]
fn keys_of_an_account_with_real_money_are_refused_before_any_request() {
    let refused = AlpacaVenue::new(keys("AKREAL")).unwrap_err();
    assert!(refused.to_string().contains("real money"), "{refused}");
    assert!(!refused.to_string().contains("AKREAL"));
    AlpacaVenue::new(keys("PKTEST")).unwrap();
}

/// Every Rust file of the program that is not a test.
fn sources(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        let name = entry.file_name().into_string().unwrap();
        if path.is_dir() {
            if name != "tests" && name != "target" {
                sources(&path, found);
            }
        } else if name.ends_with(".rs") && !name.ends_with("tests.rs") {
            found.push(path);
        }
    }
}

/// Fails if anybody adds the address of Alpaca's real-money accounts, or a way to choose one.
#[test]
fn no_address_of_an_account_with_real_money_is_in_the_program() {
    assert_eq!(PAPER_BASE_URL, "https://paper-api.alpaca.markets");
    let venue = AlpacaVenue::new(keys("PKTEST")).unwrap();
    assert_eq!(venue.base_url(), PAPER_BASE_URL);

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    sources(&root.join("src"), &mut files);
    sources(&root.join("crates"), &mut files);
    assert!(files.len() > 100, "{} files", files.len());
    let mut paper_addresses = 0;
    let mut data_addresses = 0;
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap().to_lowercase();
        for (at, _) in text.match_indices("alpaca.markets") {
            let prefix = &text[..at];
            if prefix.ends_with("https://paper-api.") {
                paper_addresses += 1;
            } else if prefix.ends_with("https://data.") && file.ends_with("actions/alpaca.rs") {
                data_addresses += 1;
            } else {
                panic!("{} has another Alpaca address", file.display());
            }
        }
        let sets = text.matches("base_url: paper_base_url").count();
        let inside = file.ends_with("brokers/alpaca.rs");
        assert_eq!(sets, usize::from(inside), "{}", file.display());
    }
    assert_eq!(paper_addresses, 1, "the paper constant and nothing else");
    assert_eq!(
        data_addresses, 1,
        "the read-only market data constant and nothing else"
    );
}

#[test]
fn a_deposit_does_not_hide_a_loss() {
    let today = |change: Decimal, moved: Option<Decimal>| {
        let state = AccountState {
            cash: dec!(0),
            equity: dec!(1000) + change,
            last_equity: dec!(1000),
            moved,
            holdings: Vec::new(),
            open_orders: Vec::new(),
        };
        state.today()
    };
    assert_eq!(today(dec!(50), Some(dec!(600))), dec!(-550));
    assert_eq!(today(dec!(-600), Some(dec!(-600))), dec!(-600));
    assert_eq!(today(dec!(-10), Some(dec!(0))), dec!(-10));
    assert_eq!(today(dec!(-10), None), dec!(-10));
}
