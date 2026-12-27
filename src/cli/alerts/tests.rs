use super::*;
use crate::cli::config::WorkspaceConfig;
use std::time::Instant;
use stockwise_types::{Bar, BookLevel, OrderBookL2, Qty};
use stockwise_venues::MemoryKeyring;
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
    let new = |url| deliver::address(Target::Webhook, url);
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
        assert!(!err.contains("sekrit"), "{err}");
    }
}

#[test]
fn addresses_are_saved_checked_and_never_quoted() {
    let store = MemoryKeyring::default();
    let missing = notify::lookup(Target::Slack, None, None, &store).unwrap_err();
    assert!(missing.contains("stockwise alert set slack"), "{missing}");
    assert!(missing.contains("STOCKWISE_ALERT_SLACK"), "{missing}");
    for (target, bad) in [
        (Target::Slack, "http://example.com/sekrit"),
        (
            Target::Telegram,
            "https://api.telegram.org/botsekrit/sendMessage",
        ),
        (Target::PagerDuty, "sek rit"),
        (Target::PagerDuty, "https://events.pagerduty.com/sekrit"),
    ] {
        let err = commands::save(target, bad, &store).unwrap_err().to_string();
        assert!(!err.contains("sek"), "{err}");
    }
    commands::save(Target::Slack, "https://hooks.slack.com/sekrit\n", &store).unwrap();
    let found = notify::lookup(Target::Slack, None, None, &store).unwrap();
    assert!(matches!(found, deliver::Address::Slack(_)));
    assert!(!format!("{found:?}").contains("sekrit"), "{found:?}");
}

#[test]
fn each_target_gets_its_own_shape() {
    let lost = Notice::new(Kind::ConnectionLost, "yahoo", "price feed yahoo lost");
    let back = Notice::new(Kind::ConnectionBack, "yahoo", "price feed yahoo is back");
    let body = |target, saved, notice: &Notice| {
        deliver::body(&deliver::address(target, saved).unwrap(), notice, "7")
    };
    let slack = body(Target::Slack, "https://hooks.slack.com/x", &lost);
    assert_eq!(
        slack,
        serde_json::json!({ "text": "price feed yahoo lost" })
    );
    let discord = body(Target::Discord, "https://discord.com/x", &lost);
    assert_eq!(discord["content"], "price feed yahoo lost");
    let telegram = "https://api.telegram.org/botT/sendMessage?chat_id=-42";
    let telegram = body(Target::Telegram, telegram, &lost);
    assert_eq!(
        telegram,
        serde_json::json!({ "chat_id": "-42", "text": "price feed yahoo lost" })
    );
    let down = body(Target::PagerDuty, "abc123", &lost);
    let up = body(Target::PagerDuty, "abc123", &back);
    assert_eq!(down["routing_key"], "abc123");
    assert_eq!(down["event_action"], "trigger");
    assert_eq!(up["event_action"], "resolve");
    assert_eq!(down["dedup_key"], up["dedup_key"]);
    let webhook = body(Target::Webhook, "https://example.com/x", &lost);
    assert_eq!(webhook["event"], "connection_lost");
    assert_eq!(webhook["subject"], "yahoo");
    assert_eq!(webhook["id"], "7");
    assert!(!Target::PagerDuty.wants(Kind::OrderFilled));
    assert!(Target::PagerDuty.wants(Kind::OrderRefused));
}

#[test]
fn text_from_outside_cannot_break_a_message_or_mention_anyone() {
    let hostile = "<!channel> @everyone **x** `y`\nsecond\u{202e}line & <@U1>";
    let notice = Notice::new(Kind::OrderRefused, hostile, hostile.repeat(40))
        .with("order_id", hostile.to_string());
    let telegram = "https://api.telegram.org/botT/sendMessage?chat_id=1";
    for (target, saved) in [
        (Target::Webhook, "https://example.com/x"),
        (Target::Slack, "https://example.com/x"),
        (Target::Discord, "https://example.com/x"),
        (Target::Telegram, telegram),
        (Target::PagerDuty, "abc123"),
    ] {
        let address = deliver::address(target, saved).unwrap();
        let body = deliver::body(&address, &notice, "1");
        let sent = body.to_string();
        assert!(!sent.contains("@everyone"), "{target:?}: {sent}");
        assert!(!sent.contains("\\n"), "{target:?}: {sent}");
        assert!(!sent.contains('\u{202e}'), "{target:?}");
        assert!(sent.len() < 8000, "{target:?}: {}", sent.len());
        match target {
            Target::Slack => assert!(!sent.contains('<') && !sent.contains('>'), "{sent}"),
            Target::Discord => {
                let content = body["content"].as_str().unwrap();
                assert!(content.contains(r"\*\*x\*\*"), "{content}");
                assert_eq!(body["allowed_mentions"]["parse"], serde_json::json!([]));
            }
            Target::Telegram => assert!(body.get("parse_mode").is_none()),
            _ => {}
        }
    }
}

fn message(kind: Kind, subject: &str, text: &str) -> (Notice, Vec<Target>) {
    (Notice::new(kind, subject, text), vec![Target::Slack])
}

#[test]
fn a_flapping_connection_ends_with_its_state_and_a_count() {
    let mut limiter = notify::Limiter::default();
    let start = Instant::now();
    let at = |seconds| start + Duration::from_secs(seconds);
    let lost = || message(Kind::ConnectionLost, "yahoo", "lost");
    let back = || message(Kind::ConnectionBack, "yahoo", "back");
    assert!(limiter.admit(lost(), at(0)).is_some());
    for n in 1..4 {
        assert!(limiter.admit(back(), at(n)).is_none());
        assert!(limiter.admit(lost(), at(n)).is_none());
    }
    assert!(limiter.admit(back(), at(5)).is_none());
    assert!(limiter.due(at(30), false).is_empty());
    let due = limiter.due(at(60), false);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].0.message, "back (6 more like this left out)");
}

#[test]
fn a_burst_is_cut_and_counted_and_the_daily_loss_is_said_once() {
    let mut limiter = notify::Limiter::default();
    let now = Instant::now();
    let passed = (0..40)
        .filter(|n| {
            let one = message(Kind::OrderRefused, "AAPL", &format!("refused {n}"));
            limiter.admit(one, now).is_some()
        })
        .count();
    assert_eq!((passed, limiter.left_out()), (30, 10));
    let mut limiter = notify::Limiter::default();
    let loss = || message(Kind::DailyLoss, "USD", "loss");
    assert!(limiter.admit(loss(), now).is_some());
    let later = now + Duration::from_secs(3600);
    assert!(limiter.admit(loss(), later).is_none());
    assert!(limiter.due(later, true).is_empty());
}

#[test]
fn risk_messages_get_through_a_busy_minute_and_only_what_goes_out_counts_as_told() {
    let mut limiter = notify::Limiter::default();
    let start = Instant::now();
    let at = |seconds| start + Duration::from_secs(seconds);
    let fill = |n: u32| message(Kind::OrderFilled, &format!("S{n}"), "filled");
    for n in 0..30 {
        assert!(limiter.admit(fill(n), at(0)).is_some());
    }
    let loss = || message(Kind::DailyLoss, "USD", "loss");
    for urgent in [
        loss(),
        message(Kind::KillSwitch, "settings", "kill switch on"),
        message(Kind::OrderBlocked, "AAPL", "blocked"),
        message(Kind::ConnectionLost, "yahoo", "lost"),
        message(Kind::RunFailed, "sma-cross", "`run --once` failed"),
        message(Kind::RunMissed, "sma-cross", "a day was missed"),
    ] {
        assert!(limiter.admit(urgent, at(5)).is_some());
    }
    let back = message(Kind::ConnectionBack, "yahoo", "back");
    assert!(limiter.admit(back, at(6)).is_none());
    assert!(limiter.admit(loss(), at(3_600)).is_none());
    // There was no room for this one, so it is not taken as told.
    let refused = || message(Kind::OrderRefused, "MSFT", "refused");
    assert!(limiter.admit(refused(), at(10)).is_none());
    assert!(limiter.admit(refused(), at(61)).is_some());
    let due = limiter.due(at(70), false);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].0.kind, Kind::ConnectionBack);
}

#[test]
fn a_held_message_waits_for_room() {
    let mut limiter = notify::Limiter::default();
    let start = Instant::now();
    let at = |seconds| start + Duration::from_secs(seconds);
    let above = || message(Kind::Alert, "AAPL", "above");
    let fill = |n: u32| message(Kind::OrderFilled, &format!("S{n}"), "filled");
    assert!(limiter.admit(above(), at(0)).is_some());
    assert!(limiter.admit(above(), at(1)).is_none());
    for n in 0..29 {
        assert!(limiter.admit(fill(n), at(30)).is_some());
    }
    assert!(limiter.admit(fill(29), at(60)).is_some());
    assert!(limiter.due(at(60), false).is_empty());
    assert_eq!(limiter.next_due(), Some(at(90)));
    assert_eq!(limiter.due(at(90), false).len(), 1);
}

#[tokio::test]
async fn the_daily_loss_reaches_the_target_after_a_busy_minute() {
    let (url, mut seen) = server(reply("200 OK", "")).await;
    let notifier = notify::Notifier::start(Arc::new(move |target| deliver::address(target, &url)));
    let sender = notifier.sender();
    for n in 0..40 {
        let filled = Notice::new(Kind::OrderFilled, format!("S{n}"), "filled");
        sender.send(filled, vec![Target::Webhook]);
    }
    let loss = Notice::new(Kind::DailyLoss, "USD", "loss").with("day", "20446");
    sender.send(loss, vec![Target::Webhook]);
    tokio::task::spawn_blocking(move || drop(notifier))
        .await
        .unwrap();
    let got: Vec<String> = std::iter::from_fn(|| seen.try_recv().ok()).collect();
    assert_eq!(got.len(), 31);
    assert!(
        got.iter()
            .any(|r| r.contains(r#""event":"daily_loss_limit""#))
    );
}

#[test]
fn a_keyring_that_keeps_asking_does_not_hold_the_command_open() {
    let notifier = notify::Notifier::start(Arc::new(|_| {
        std::thread::sleep(Duration::from_secs(60));
        Err("never answered".into())
    }));
    let one = Notice::new(Kind::OrderFilled, "AAPL", "filled");
    notifier.sender().send(one, vec![Target::Slack]);
    let began = Instant::now();
    drop(notifier);
    assert!(began.elapsed() < Duration::from_secs(10));
}

#[test]
fn pagerduty_keeps_one_incident_a_day_and_is_not_woken_for_one_symbol() {
    let pagerduty = deliver::address(Target::PagerDuty, "abc123").unwrap();
    let loss = Notice::new(Kind::DailyLoss, "USD", "loss").with("day", "20446");
    let body = deliver::body(&pagerduty, &loss, "1-2-3");
    assert_eq!(body["dedup_key"], "stockwise-daily-USD-20446");
    assert!(!Target::PagerDuty.wants(Kind::SymbolLost));
    assert!(!Target::PagerDuty.wants(Kind::SymbolBack));
}

#[test]
fn a_switch_that_stops_every_symbol_is_said_once() {
    let mut limiter = notify::Limiter::default();
    let now = Instant::now();
    let mut told = |symbol: &str, rule: &str| {
        let (notice, targets) = message(Kind::OrderBlocked, symbol, "blocked");
        limiter
            .admit((notice.with("rule", rule), targets), now)
            .is_some()
    };
    assert!(told("AAPL", "kill switch"));
    assert!(!told("MSFT", "kill switch"));
    assert!(told("AAPL", "order notional"));
    assert!(told("MSFT", "order notional"));
}

#[tokio::test]
async fn a_target_that_is_behind_gets_every_urgent_message_and_the_newest_others() {
    let ok = || reply("200 OK", "");
    // The second message is turned down, so the count has to wait for one that arrives.
    let (url, mut seen) = servers(vec![ok(), reply("400 No", ""), ok()]).await;
    let resolve: notify::Resolve = Arc::new(move |target| deliver::address(target, &url));
    let (urgent, first) = tokio::sync::mpsc::unbounded_channel();
    let (routine, then) = tokio::sync::broadcast::channel(notify::KEPT);
    for n in 0..notify::KEPT + 5 {
        let filled = Notice::new(Kind::OrderFilled, "AAPL", format!("filled {n};"));
        routine.send((filled, format!("{n}"))).unwrap();
    }
    let kill = Notice::new(Kind::KillSwitch, "settings", "kill switch on");
    urgent.send((kill, "kill".into())).unwrap();
    drop((urgent, routine));
    notify::worker(Target::Webhook, resolve, first, then).await;
    let got: Vec<String> = std::iter::from_fn(|| seen.try_recv().ok()).collect();
    assert_eq!(got.len(), notify::KEPT + 1);
    assert!(got[0].contains("kill switch on"));
    for (request, n) in [(&got[1], 5), (&got[2], 6)] {
        let said = format!("filled {n}; (5 older alerts left out: webhook was behind)");
        assert!(request.contains(&said), "{request}");
    }
    assert!(!got[3].contains("left out"), "{}", got[3]);
}

#[tokio::test]
async fn a_risk_message_is_tried_until_the_target_takes_it_and_a_fill_is_not() {
    // Too long a wait for the second try inside one delivery.
    let busy = || reply("503 Busy", "retry-after: 60\r\n");
    let (url, mut seen) = servers(vec![busy(), busy(), reply("200 OK", "")]).await;
    let resolve: notify::Resolve = Arc::new(move |target| deliver::address(target, &url));
    let (urgent, first) = tokio::sync::mpsc::unbounded_channel();
    let (routine, then) = tokio::sync::broadcast::channel(notify::KEPT);
    let filled = Notice::new(Kind::OrderFilled, "AAPL", "filled");
    routine.send((filled, "1".into())).unwrap();
    let worker = tokio::spawn(notify::worker(Target::Slack, resolve, first, then));
    assert!(seen.recv().await.unwrap().contains("filled"));
    let loss = Notice::new(Kind::DailyLoss, "paper", "daily loss limit reached");
    urgent.send((loss, "2".into())).unwrap();
    for _ in 0..2 {
        assert!(seen.recv().await.unwrap().contains("daily loss"));
    }
    drop((urgent, routine));
    worker.await.unwrap();
    assert!(seen.try_recv().is_err(), "sent again after it arrived");
}

#[tokio::test]
async fn a_command_that_ends_does_not_wait_for_a_target_that_is_down() {
    let (url, mut seen) = server(reply("503 Busy", "retry-after: 60\r\n")).await;
    let resolve: notify::Resolve = Arc::new(move |target| deliver::address(target, &url));
    let (urgent, first) = tokio::sync::mpsc::unbounded_channel();
    let (routine, then) = tokio::sync::broadcast::channel(notify::KEPT);
    let kill = Notice::new(Kind::KillSwitch, "settings", "kill switch on");
    urgent.send((kill, "1".into())).unwrap();
    let worker = tokio::spawn(notify::worker(Target::Slack, resolve, first, then));
    seen.recv().await.unwrap();
    drop((urgent, routine));
    let ended = tokio::time::timeout(Duration::from_secs(5), worker).await;
    ended.expect("the worker went on trying").unwrap();
}

#[test]
fn a_late_message_says_when_it_happened() {
    let mut notice = Notice::new(Kind::OrderFilled, "AAPL", "filled");
    let slack = deliver::address(Target::Slack, "https://example.com/x").unwrap();
    let webhook = deliver::address(Target::Webhook, "https://example.com/x").unwrap();
    assert_eq!(deliver::body(&slack, &notice, "1")["text"], "filled");
    notice.at = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let said = "filled (happened 2023-11-14 22:13 UTC)";
    assert_eq!(deliver::body(&slack, &notice, "1")["text"], said);
    let body = deliver::body(&webhook, &notice, "1");
    assert_eq!(body["time"], "2023-11-14T22:13:20Z");
    assert_eq!(
        (&body["message"], &body["text"]),
        (&"filled".into(), &said.into())
    );
}

#[test]
fn a_target_that_never_answers_does_not_hold_up_the_sender() {
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/sekrit", silent.local_addr().unwrap());
    let notifier = notify::Notifier::start(Arc::new(move |target| deliver::address(target, &url)));
    let sender = notifier.sender();
    let began = Instant::now();
    for n in 0..1000 {
        let one = Notice::new(Kind::OrderRefused, "AAPL", format!("refused {n}"));
        sender.send(one, vec![Target::Webhook]);
    }
    assert!(began.elapsed() < Duration::from_secs(1));
    let began = Instant::now();
    drop(notifier);
    assert!(began.elapsed() < Duration::from_secs(10));
}

fn quoted(bid: &str, ask: &str, ts_ns: i64) -> Tick {
    Tick {
        bid: Some(px(bid)),
        ask: Some(px(ask)),
        ..tick("AAPL", bid, ts_ns)
    }
}

#[test]
fn spread_fires_when_wide_and_says_when_a_feed_has_none() {
    let none = BTreeMap::new();
    let mut a = alert("AAPL spread > 0.5%");
    assert!(
        a.evaluate(&quoted("100", "100.1", NOW), &none, NOW)
            .is_empty()
    );
    let events = a.evaluate(&quoted("100", "101", NOW + 1), &none, NOW + 1);
    assert!(
        events[0]
            .message
            .starts_with("ALERT: AAPL spread is above 0.5%"),
        "{}",
        events[0].message
    );
    let mut a = alert("AAPL spread > 0.5%");
    assert!(a.evaluate(&tick("AAPL", "100", NOW), &none, NOW).is_empty());
    assert!(a.list[0].cannot_said);
    // One cent on a large price is still a spread.
    let mut a = alert("AAPL spread > 0.00001%");
    let tight = quoted("47135.06", "47135.07", NOW);
    assert_eq!(a.evaluate(&tight, &none, NOW).len(), 1);
}

#[test]
fn a_book_is_judged_on_exact_sizes_also_without_bids_and_near_the_edge() {
    let book = |bid: Option<&str>, ask: &str| {
        Data::Book(OrderBookL2 {
            instrument: "COINBASE:BTC-USD".parse().unwrap(),
            ts_ns: NOW,
            bids: bid.map(|size| level("100", size)).into_iter().collect(),
            asks: vec![level("101", ask)],
        })
    };
    // 0.604, which is 0.6 only when rounded.
    let mut a = alert("COINBASE:BTC-USD imbalance > 0.6");
    assert!(a.list[0].check_data(&book(Some("4.01"), "0.99")).is_some());
    let mut a = alert("COINBASE:BTC-USD imbalance < -0.6");
    assert!(a.list[0].check_data(&book(None, "1")).is_some());
    // Armed again just inside -1.
    let mut a = alert("COINBASE:BTC-USD imbalance > -0.98");
    assert!(a.list[0].check_data(&book(Some("1"), "1")).is_some());
    assert!(a.list[0].check_data(&book(None, "1")).is_none());
    assert!(a.list[0].check_data(&book(Some("1"), "1")).is_some());
}

fn level(price: &str, qty: &str) -> BookLevel {
    BookLevel {
        price: px(price),
        qty: Qty::new(Decimal::from_str(qty).unwrap()),
    }
}

#[test]
fn imbalance_fires_on_the_book_and_says_when_there_is_none() {
    let mut a = alert("COINBASE:BTC-USD imbalance > 0.6");
    let book = |bid_size| {
        Data::Book(OrderBookL2 {
            instrument: "COINBASE:BTC-USD".parse().unwrap(),
            ts_ns: NOW,
            bids: vec![level("100", bid_size)],
            asks: vec![level("101", "1")],
        })
    };
    assert!(a.list[0].check_data(&book("1")).is_none());
    let event = a.list[0].check_data(&book("9")).unwrap();
    assert!(
        event
            .message
            .contains("imbalance is above 0.6 (0.8: 9 bid, 1 offered"),
        "{}",
        event.message
    );
    let mut a = alert("AAPL imbalance > 0.6");
    let unsupported = Data::Failed(VenueError::Unsupported("no book".into()));
    assert!(a.list[0].check_data(&unsupported).is_none());
    assert!(a.list[0].cannot_said);
}

#[test]
fn an_indicator_fires_on_a_finished_bar() {
    let mut a = alert("AAPL close crosses above sma(3)");
    assert_eq!(a.list[0].rule, Rule::Indicator);
    let bars = |closes: &[&str]| {
        let bar = |(n, close): (i64, &&str)| Bar {
            instrument: "AAPL".parse().unwrap(),
            open_ts_ns: NOW + n * MINUTE,
            close_ts_ns: NOW + (n + 1) * MINUTE,
            open: px(close),
            high: px(close),
            low: px(close),
            close: px(close),
            volume: Decimal::ZERO,
        };
        Data::Bars((0..).zip(closes).map(bar).collect())
    };
    assert!(a.list[0].check_data(&bars(&["10", "9", "8"])).is_none());
    let event = a.list[0]
        .check_data(&bars(&["10", "9", "8", "12"]))
        .unwrap();
    assert!(
        event
            .message
            .contains("crosses above sma(3) on the daily bar"),
        "{}",
        event.message
    );
    // Two bars finished since: it crossed on the first and stayed above on the second.
    let mut a = alert("AAPL close crosses above sma(3)");
    assert!(
        a.list[0]
            .check_data(&bars(&["10", "9", "8", "8"]))
            .is_none()
    );
    let event = a.list[0].check_data(&bars(&["10", "9", "8", "8", "12", "12"]));
    assert!(event.unwrap().message.contains("(close 12)"));
    assert!(parse("AAPL rsi(14)>70").is_ok());
    assert!(Alerts::new(&[spec("AAPL 1m rsi(14) > 70")], None).is_ok());
    assert!(Alerts::new(&[spec("AAPL nonsense(3) > 1")], None).is_err());
}

/// Yahoo lists some Indian holidays with the close of the day before and no volume.
#[test]
fn an_indian_day_without_trading_is_no_bar_for_an_indicator() {
    const DAY_NS: i64 = 86_400 * 1_000_000_000;
    let fired = |symbol: &str, when: &str, last: (&str, i64)| {
        let id: InstrumentId = symbol.parse().unwrap();
        let bar = |(day, (price, volume)): (i64, (&str, i64))| {
            let price = Price::try_new(price.parse().unwrap()).unwrap();
            Bar {
                instrument: id.clone(),
                open_ts_ns: NOW + (day - 10) * DAY_NS,
                close_ts_ns: NOW + (day - 10) * DAY_NS + DAY_NS / 4,
                open: price,
                high: price,
                low: price,
                close: price,
                volume: volume.into(),
            }
        };
        let mut alerts = alert(&format!("{symbol} {when}"));
        let traded = [("100", 5_000), ("90", 6_000), ("110", 5_500)];
        let mut look = |days: &[(&str, i64)]| {
            let history = stockwise_venues::History {
                bars: (0..).zip(days.iter().copied()).map(bar).collect(),
                ..Default::default()
            };
            let bars = alerts.list[0].indicator.as_ref().unwrap();
            let bars = bars.bars(&id, history);
            alerts.list[0].check_data(&Data::Bars(bars)).is_some()
        };
        assert!(!look(&traded), "{symbol} {when}");
        look(&[&traded[..], &[last]].concat())
    };
    let idle = ("110", 0);
    assert!(!fired("INFY.NS", "volume < 100", idle));
    // The day before was 110 against an average of 100, and the holiday is no second day like it.
    assert!(!fired("INFY.NS", "sma(2) > 105", idle));
    // A price that moved was traded at, and minutes and other markets are left as they are.
    assert!(fired("INFY.NS", "volume < 100", ("111", 0)));
    assert!(fired("INFY.NS", "1m volume < 100", idle));
    assert!(fired("AAPL", "volume < 100", idle));
}

/// Answer each connection with `response`; hand back what was asked.
async fn server(response: String) -> (String, tokio::sync::mpsc::UnboundedReceiver<String>) {
    servers(vec![response]).await
}

/// Answer the connections with `responses` in turn, then with the last of them.
pub(in crate::cli) async fn servers(
    mut responses: Vec<String>,
) -> (String, tokio::sync::mpsc::UnboundedReceiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/sekrit", listener.local_addr().unwrap());
    let (send, seen) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut request = Vec::new();
            let mut chunk = [0; 1024];
            // A long body comes in parts, and one of them can end like the whole.
            let whole = |request: &[u8]| {
                let text = String::from_utf8_lossy(request).to_lowercase();
                let (head, _) = text.split_once("\r\n\r\n")?;
                let (_, length) = head.split_once("content-length: ")?;
                let length: usize = length.lines().next()?.trim().parse().ok()?;
                let start = request.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
                (request.len() >= start + length).then_some(())
            };
            while whole(&request).is_none() {
                match socket.read(&mut chunk).await {
                    Ok(n) if n > 0 => request.extend_from_slice(&chunk[..n]),
                    _ => break,
                }
            }
            let _ = send.send(String::from_utf8_lossy(&request).into_owned());
            let _ = socket.write_all(responses[0].as_bytes()).await;
            if responses.len() > 1 {
                responses.remove(0);
            }
        }
    });
    (url, seen)
}

pub(in crate::cli) fn reply(status: &str, extra: &str) -> String {
    format!("HTTP/1.1 {status}\r\n{extra}content-length: 0\r\nconnection: close\r\n\r\n")
}

/// How often a target that answers so is asked for one message.
async fn tries(status: &str, extra: &str, tells_repeats: bool) -> usize {
    let (url, mut seen) = server(reply(status, extra)).await;
    let body = serde_json::json!({"text": "hi"});
    deliver::post(&url, &body, tells_repeats).await.unwrap_err();
    let asked: Vec<String> = std::iter::from_fn(|| seen.try_recv().ok()).collect();
    // The second try is the same message.
    let bodies: Vec<&str> = asked
        .iter()
        .filter_map(|r| r.split("\r\n\r\n").nth(1))
        .collect();
    assert_eq!(bodies, vec![r#"{"text":"hi"}"#; asked.len()]);
    asked.len()
}

#[tokio::test]
async fn a_message_is_tried_again_only_when_it_cannot_arrive_twice_unnoticed() {
    assert_eq!(tries("500 Oops", "", true).await, 2);
    assert_eq!(tries("500 Oops", "", false).await, 1);
    assert_eq!(tries("503 Busy", "", false).await, 2);
    assert_eq!(tries("429 Slow", "retry-after: 1\r\n", false).await, 2);
    assert_eq!(tries("429 Slow", "retry-after: 60\r\n", false).await, 1);
    assert_eq!(tries("404 Gone", "", true).await, 1);
}

#[tokio::test]
async fn webhook_posts_json_and_refuses_redirects() {
    let body = serde_json::json!({"text": "hi", "content": "hi"});
    let (url, mut seen) = server(reply("200 OK", "")).await;
    deliver::post(&url, &body, false).await.unwrap();
    let request = seen.recv().await.unwrap();
    assert!(request.starts_with("POST /sekrit "), "{request}");
    assert!(request.ends_with(r#"{"text":"hi","content":"hi"}"#));

    let (target, mut target_seen) = server(reply("200 OK", "")).await;
    let location = format!("location: {target}\r\n");
    let (url, _seen) = server(reply("302 Found", &location)).await;
    let err = deliver::post(&url, &body, true).await.unwrap_err();
    assert_eq!(err.why, "the server answered 302");
    assert!(!err.passing);
    assert!(target_seen.try_recv().is_err());

    let err = deliver::post("http://127.0.0.1:1/sekrit", &body, false)
        .await
        .unwrap_err();
    assert!(!err.why.contains("sekrit"), "{}", err.why);
    assert!(err.passing);
}

#[test]
fn an_indicator_level_in_pence_never_fires_on_bars_in_pounds() {
    let pence = stockwise_types::QuoteUnit::from_feed("GBp").unwrap();
    let price = Price::try_new(dec!(1.2705)).unwrap();
    let id: InstrumentId = "VOD.L".parse().unwrap();
    let bar = Bar {
        instrument: id.with_unit(pence),
        open_ts_ns: NOW - 86_400 * 1_000_000_000,
        close_ts_ns: NOW - 1,
        open: price,
        high: price,
        low: price,
        close: price,
        volume: dec!(50),
    };
    for (when, fires) in [
        ("VOD.L close < 126", false),
        ("VOD.L 126 > sma(1)", false),
        ("VOD.L close < 1.3", true),
        // Not a price, so the number means what it says.
        ("VOD.L volume < 126", true),
    ] {
        let mut alerts = alert(when);
        let fired = alerts.list[0].check_data(&Data::Bars(vec![bar.clone()]));
        assert_eq!(fired.is_some(), fires, "{when}");
        assert_eq!(alerts.list[0].small_said, !fires, "{when}");
    }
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
