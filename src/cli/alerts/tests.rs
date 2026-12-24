use super::*;
use crate::cli::config::WorkspaceConfig;
use stockwise_types::Qty;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// 2026-12-22 15:04:00 UTC.
const NOW: i64 = 1_797_951_840 * 1_000_000_000;
const MINUTE: i64 = 60 * 1_000_000_000;

fn px(raw: &str) -> Price {
    Price::try_new(Decimal::from_str(raw).unwrap()).unwrap()
}

fn tick(symbol: &str, price: &str, ts_ns: i64) -> Tick {
    Tick {
        instrument: symbol.parse().unwrap(),
        ts_ns,
        last: px(price),
        size: Qty::default(),
        bid: None,
        ask: None,
        session: SessionState::Regular,
    }
}

fn spec(when: &str) -> AlertSpec {
    AlertSpec {
        when: when.into(),
        note: None,
        notify: Vec::new(),
    }
}

fn alert(when: &str) -> Alerts {
    Alerts::new(&[spec(when)], None).unwrap()
}

/// Feed `prices` one minute apart; the messages each one caused.
fn play(when: &str, prices: &[&str]) -> Vec<Option<String>> {
    let mut alerts = alert(when);
    let symbol = alerts.list[0].id.to_string();
    let closes = BTreeMap::from([(alerts.list[0].id.clone(), (px("100"), NOW))]);
    prices
        .iter()
        .zip(0..)
        .map(|(price, n)| {
            let at = NOW + n * MINUTE / 10;
            let fired = alerts.evaluate(&tick(&symbol, price, at), &closes, at);
            fired.into_iter().next().map(|e| e.message)
        })
        .collect()
}

fn fired(when: &str, prices: &[&str]) -> Vec<bool> {
    play(when, prices).iter().map(Option::is_some).collect()
}

#[test]
fn conditions_are_read_and_bad_ones_explained() {
    let level = |raw: &str| Decimal::from_str(raw).unwrap();
    let ok = |when| parse(when).unwrap();
    assert_eq!(ok("AAPL > 350"), ("AAPL".into(), Rule::Above(level("350"))));
    assert_eq!(
        ok("RELIANCE.NS<1200.50"),
        ("RELIANCE.NS".into(), Rule::Below(level("1200.50")))
    );
    assert_eq!(ok("NVDA +5%").1, Rule::Change(level("5")));
    assert_eq!(ok("NVDA -2.5%").1, Rule::Change(level("-2.5")));
    assert_eq!(ok("^NSEI Crosses 26000").1, Rule::Crosses(level("26000")));
    for bad in [
        "AAPL",
        "AAPL > ",
        "AAPL >= 350",
        "AAPL > 1,200",
        "AAPL > -1",
        "AAPL = 3",
        "NVDA 5%",
        "NVDA +0%",
        "NVDA -100%",
    ] {
        assert!(parse(bad).is_err(), "{bad}");
    }
    let Err(err) = Alerts::new(&[spec("AAPL above 3")], None) else {
        panic!("accepted");
    };
    assert!(err.to_string().contains("alert `AAPL above 3`"), "{err}");
}

#[test]
fn fires_once_and_again_only_after_it_was_clearly_false() {
    // Exactly the level is not above it; jitter on the line says nothing more.
    assert_eq!(
        fired(
            "AAPL > 350",
            &["349", "350", "350.01", "349.99", "350.01", "349.65", "351"]
        ),
        [false, false, true, false, false, false, true]
    );
    assert_eq!(
        fired(
            "AAPL < 350",
            &["351", "349.99", "350.01", "349", "350.35", "349"]
        ),
        [false, true, false, false, false, true]
    );
    let said = play("AAPL > 350", &["351.20"]);
    assert_eq!(
        said[0].as_deref(),
        Some("ALERT: AAPL is above 350 (351.20 at 15:04 UTC), already true when watching began")
    );
}

#[test]
fn percent_change_is_exact() {
    assert_eq!(
        fired(
            "NVDA +5%",
            &["104.995", "105", "104.9", "105", "104.8", "106"]
        ),
        [false, true, false, false, false, true]
    );
    assert_eq!(
        fired("NVDA -5%", &["96", "95.001", "95"]),
        [false, false, true]
    );
    assert!(
        play("NVDA -5%", &["99", "94"])[1]
            .as_deref()
            .unwrap()
            .contains("is down 5% or more since the previous close (-6.00%, 94 at")
    );
}

#[test]
fn crosses_fires_both_ways_but_not_at_the_start_or_on_jitter() {
    assert_eq!(
        fired(
            "^NSEI crosses 26000",
            &[
                "26100", "25990", "26001", "25999", "25900", "26000", "26001"
            ]
        ),
        [false, true, false, false, false, false, true]
    );
    assert_eq!(
        fired("^NSEI crosses 26000", &["26000", "26000", "26100"]),
        [false, false, false]
    );
    // A real move back before the price ever got clear of the line is still told.
    assert_eq!(
        fired("^NSEI crosses 26000", &["25900", "26001", "25900"]),
        [false, true, true]
    );
}

#[test]
fn an_old_price_never_fires_or_rearms() {
    let none = BTreeMap::new();
    let close = NOW - 18 * 60 * MINUTE;
    // Old and false: nothing now, and a gap at the open still fires.
    let mut a = alert("AAPL > 350");
    assert!(
        a.evaluate(&tick("AAPL", "340", close), &none, NOW)
            .is_empty()
    );
    assert!(
        a.evaluate(&tick("AAPL", "360", close + MINUTE), &none, NOW)
            .is_empty()
    );
    assert_eq!(a.evaluate(&tick("AAPL", "360", NOW), &none, NOW).len(), 1);
    // Old and true: said once, with its date.
    let mut a = alert("AAPL > 350");
    let first = a.evaluate(&tick("AAPL", "360", close), &none, NOW);
    assert!(
        first[0]
            .message
            .contains("2026-12-21 21:04 UTC, the last price there is)"),
        "{}",
        first[0].message
    );
    assert!(a.evaluate(&tick("AAPL", "361", NOW), &none, NOW).is_empty());
    // A price older than the last one seen is ignored.
    let mut a = alert("AAPL > 350");
    a.evaluate(&tick("AAPL", "340", NOW), &none, NOW);
    assert!(
        a.evaluate(&tick("AAPL", "360", NOW - MINUTE), &none, NOW)
            .is_empty()
    );
    // Closed-market ticks never count as a change.
    let mut a = alert("AAPL +5%");
    let closes = BTreeMap::from([(a.list[0].id.clone(), (px("100"), NOW))]);
    let mut closed = tick("AAPL", "120", NOW);
    closed.session = SessionState::Closed;
    assert!(a.evaluate(&closed, &closes, NOW).is_empty());
    // Nor does a closed market's tick cross a price level.
    let mut a = alert("AAPL > 350");
    a.evaluate(&tick("AAPL", "340", NOW), &none, NOW);
    let mut closed = tick("AAPL", "360", NOW);
    closed.session = SessionState::Closed;
    assert!(a.evaluate(&closed, &none, NOW).is_empty());
    // A change that comes true after a wait is not "already true".
    let mut a = alert("AAPL +5%");
    let closes = BTreeMap::from([(a.list[0].id.clone(), (px("100"), NOW))]);
    let mut early = tick("AAPL", "101", NOW - MINUTE);
    early.session = SessionState::PreMarket;
    assert!(a.evaluate(&early, &closes, NOW).is_empty());
    let events = a.evaluate(&tick("AAPL", "106", NOW), &closes, NOW);
    assert!(!events[0].message.contains("already"));
}

#[test]
fn a_previous_close_from_the_session_before_is_not_used() {
    let mut a = alert("AAPL +5%");
    let id = a.list[0].id.clone();
    let yesterday = BTreeMap::from([(id.clone(), (px("100"), NOW - 18 * 60 * MINUTE))]);
    assert!(
        a.evaluate(&tick("AAPL", "110", NOW), &yesterday, NOW)
            .is_empty()
    );
    let today = BTreeMap::from([(id, (px("100"), NOW))]);
    assert_eq!(a.evaluate(&tick("AAPL", "110", NOW), &today, NOW).len(), 1);
    // The next session arms it again.
    let next = NOW + 24 * 60 * MINUTE;
    let closes = BTreeMap::from([(a.list[0].id.clone(), (px("110"), next))]);
    assert_eq!(
        a.evaluate(&tick("AAPL", "120", next), &closes, next).len(),
        1
    );
}

#[test]
fn alert_symbols_join_the_feed_once() {
    let a = Alerts::new(&[spec("AAPL > 1"), spec("INFY.NS > 1")], None).unwrap();
    let watched: Vec<InstrumentId> = vec!["AAPL".parse().unwrap()];
    let all = a.with_symbols(&watched);
    assert_eq!(all.len(), 2, "{all:?}");
}

#[test]
fn config_holds_alerts_and_hides_the_webhook() {
    let secret = "https://hooks.slack.com/services/T0/B0/sekrit";
    let cfg = WorkspaceConfig::load_from_str(&format!(
        "alert_webhook = \"{secret}\"\n[[alerts]]\nwhen = \"AAPL > 350\"\nnote = \"n\"\n\
         notify = [\"webhook\"]\n"
    ))
    .unwrap();
    assert_eq!(cfg.alerts[0].notify, ["webhook"]);
    assert_eq!(cfg.webhook.as_ref().map(|_| ()), Some(()));
    assert!(!format!("{cfg:?}").contains("sekrit"));
    assert!(!serde_json::to_string(&cfg).unwrap().contains("sekrit"));
    for broken in [
        format!("alert_webhok = \"{secret}\""),
        format!("alert_webhook = \"{secret}"),
        format!("alert_webhook = {secret}"),
        format!("refresh_ms = \"{secret}\""),
        format!("[[alerts]]\nwhen = \"a\"\nalert_webhook = \"{secret}\""),
    ] {
        let err = WorkspaceConfig::load_from_str(&broken).unwrap_err();
        let shown = format!("{:?}", anyhow::Error::from(err));
        assert!(!shown.contains("sekrit"), "{shown}");
    }
}

#[test]
fn notification_text_is_one_argument_and_never_a_script() {
    let body = "x\"; do shell script \"id\" $(id)";
    for os in ["macos", "linux"] {
        let (program, args) = deliver::desktop_command(os, body).unwrap();
        assert!(program == "osascript" || program == "notify-send");
        assert_eq!(
            args.iter().filter(|a| a.contains("shell script")).count(),
            1
        );
        assert_eq!(args.last().unwrap(), body);
    }
    assert!(deliver::desktop_command("windows", body).is_none());
}

#[test]
fn only_https_or_this_computer() {
    let new = |url| deliver::Delivery::new(Some(url), true);
    for good in [
        "https://discord.com/api/webhooks/1/x",
        "http://127.0.0.1:8000/h",
        "http://localhost/h",
        "http://[::1]:1/h",
    ] {
        assert!(new(good).is_ok(), "{good}");
    }
    for bad in [
        "http://example.com/sekrit",
        "http://localhost@example.com/sekrit",
        "http://127.0.0.1.example.com/sekrit",
        "file:///sekrit",
        "sekrit",
    ] {
        let Err(err) = new(bad) else {
            panic!("accepted {bad}");
        };
        assert!(!format!("{err:?}").contains("sekrit"), "{err:?}");
    }
    assert!(deliver::Delivery::new(None, true).is_err());
    assert!(deliver::Delivery::new(None, false).is_ok());
}

/// Answer each connection with `response`; hand back what was asked.
async fn server(response: String) -> (String, tokio::sync::mpsc::UnboundedReceiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/sekrit", listener.local_addr().unwrap());
    let (send, seen) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut request = Vec::new();
            let mut chunk = [0; 1024];
            while !request.ends_with(b"}") {
                match socket.read(&mut chunk).await {
                    Ok(n) if n > 0 => request.extend_from_slice(&chunk[..n]),
                    _ => break,
                }
            }
            let _ = send.send(String::from_utf8_lossy(&request).into_owned());
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    (url, seen)
}

fn reply(status: &str, extra: &str) -> String {
    format!("HTTP/1.1 {status}\r\n{extra}content-length: 0\r\nconnection: close\r\n\r\n")
}

#[tokio::test]
async fn webhook_posts_json_retries_once_and_refuses_redirects() {
    let body = serde_json::json!({"text": "hi", "content": "hi"});
    let (url, mut seen) = server(reply("200 OK", "")).await;
    deliver::post(&url, &body).await.unwrap();
    let request = seen.recv().await.unwrap();
    assert!(request.starts_with("POST /sekrit "), "{request}");
    assert!(request.ends_with(r#"{"text":"hi","content":"hi"}"#));

    let (url, mut seen) = server(reply("500 Oops", "")).await;
    let err = deliver::post(&url, &body).await.unwrap_err();
    assert_eq!(err, "the server answered 500");
    assert!(seen.recv().await.is_some() && seen.recv().await.is_some());
    assert!(seen.try_recv().is_err());

    let (target, mut target_seen) = server(reply("200 OK", "")).await;
    let location = format!("location: {target}\r\n");
    let (url, _seen) = server(reply("302 Found", &location)).await;
    let err = deliver::post(&url, &body).await.unwrap_err();
    assert_eq!(err, "the server answered 302");
    assert!(target_seen.try_recv().is_err());

    let err = deliver::post("http://127.0.0.1:1/sekrit", &body)
        .await
        .unwrap_err();
    assert!(!err.contains("sekrit"), "{err}");
}

#[test]
fn a_level_in_pence_never_fires_on_a_price_in_pounds() {
    let pence = stockwise_types::QuoteUnit::from_feed("GBp").unwrap();
    for (when, fires) in [("VOD.L < 120", false), ("VOD.L > 1.2", true)] {
        let mut alerts = alert(when);
        let mut quote = tick("VOD.L", "1.267", NOW);
        quote.instrument = quote.instrument.with_unit(pence);
        let fired = alerts.evaluate(&quote, &BTreeMap::new(), NOW);
        assert_eq!(!fired.is_empty(), fires, "{when}");
        assert_eq!(alerts.list[0].small_said, !fires, "{when}");
    }
}
