//! `signal check --tell-changes`, with targets on this computer only.

use super::*;
use crate::cli::alerts::tests::{reply, servers};
use crate::cli::alerts::{Courier, MAX_NEWS_CHARS, Target};
use crate::cli::signals::log::keep;
use crate::cli::signals::tell::{Sent, message, news, not_sent, targets, tell};
use std::sync::Arc;
use stockwise_engine::{News, SignalLog};
use tokio::sync::mpsc::UnboundedReceiver;

struct Told {
    courier: Courier,
    seen: UnboundedReceiver<String>,
}

impl Told {
    /// A target that answers with these states in turn, then with the last of them.
    async fn new(answers: &[&str]) -> Self {
        let answers = answers.iter().map(|status| reply(status, "")).collect();
        let (url, seen) = servers(answers).await;
        let courier = Courier::with(Arc::new(move |target: Target| {
            // Telegram's address needs a chat.
            crate::cli::alerts::address(target, &format!("{url}?chat_id=7"))
        }));
        Self { courier, seen }
    }

    /// The JSON of each message that arrived.
    fn messages(&mut self) -> Vec<Value> {
        let all = std::iter::from_fn(|| self.seen.try_recv().ok());
        let body = |request: String| {
            let (_, body) = request.split_once("\r\n\r\n").unwrap();
            serde_json::from_str(body).unwrap()
        };
        all.map(body).collect()
    }
}

/// One start of `signal check --tell-changes`: the answers are saved and what is new is told.
async fn start(
    feed: &Feed,
    vault: &TempVault,
    symbols: &[&str],
    told: &Told,
    to: &[Target],
) -> Sent {
    let path = vault.0.join("signals.db");
    let spec = rule(RULE);
    let mut rows = rows(feed, vault, RULE, symbols).await;
    keep(&mut rows, &spec, &path, feed.now_ns);
    let clock = || feed.now_ns;
    tell(&path, &rows, &spec, (to, &told.courier), &clock)
        .await
        .unwrap()
}

/// INFY gives an ENTER on 5 March, TCS an EXIT, LT holds nothing and SBIN has no price.
fn a_day() -> Feed {
    let bars = [
        ending("INFY.NS", "2026-03-06", &[110, 111]),
        ending("TCS.NS", "2026-03-06", &[110, 120, 120, 90, 90]),
        ending("LT.NS", "2026-03-06", &[]),
        ending("SBIN.NS", "2026-03-04", &[]),
        ending("^NSEI", "2026-03-06", &[]),
    ];
    Feed::new(NOW, &bars)
}

const SHARES: [&str; 4] = ["INFY.NS", "TCS.NS", "LT.NS", "SBIN.NS"];

#[tokio::test]
async fn one_message_tells_all_changes_of_a_day_once() {
    let vault = TempVault::new("told");
    let mut feed = a_day();
    let mut told = Told::new(&["200 OK"]).await;
    let notes = start(&feed, &vault, &SHARES, &told, &[Target::Webhook]).await;
    assert_eq!(notes.notes, ["the changes were sent to webhook"]);
    let messages = told.messages();
    assert_eq!(messages.len(), 1, "{messages:?}");
    let first = &messages[0];
    assert_eq!(
        first["message"],
        "Signals of your rule quick. ENTER on 5 Mar 2026: INFY.NS. EXIT on 5 Mar 2026: TCS.NS. \
         NO ANSWER for SBIN.NS: no price for 5 Mar 2026. This is the output of a rule you chose, not \
         advice."
    );
    assert_eq!(first["event"], "signals_changed");
    assert_eq!(first["subject"], "quick");
    assert_eq!(first["settings"], "sma_cross fast=2 slow=3");
    let change = |symbol: &str, signal: &str| json!({ "symbol": symbol, "signal": signal, "day": "2026-03-05", "since": "2026-03-05" });
    let changes = json!([
        change("AUTO:INFY.NS", "enter"),
        change("AUTO:TCS.NS", "exit")
    ]);
    assert_eq!(first["changes"], changes);
    let why = "no price for 5 Mar 2026";
    assert_eq!(
        first["no_answer"],
        json!([{ "symbol": "AUTO:SBIN.NS", "reason": why }])
    );

    // Later on the same day, and with the shares under other names.
    feed.now_ns += HOUR_NS;
    let again = ["NSE:INFY", "NSE:TCS", "LT.NS", "SBIN.NS"];
    let notes = start(&feed, &vault, &again, &told, &[Target::Webhook]).await;
    assert_eq!(notes.notes, ["nothing new to tell webhook"]);
    // On the next day INFY is bought and TCS is sold, as told before, and SBIN still has no price.
    feed.now_ns += DAY_NS;
    start(&feed, &vault, &SHARES, &told, &[Target::Webhook]).await;
    assert_eq!(told.messages(), [] as [Value; 0]);
}

#[tokio::test]
async fn a_message_that_failed_is_sent_at_the_next_start() {
    let vault = TempVault::new("told-late");
    let mut feed = a_day();
    let mut told = Told::new(&["404 Gone", "200 OK"]).await;
    let to = [Target::Webhook, Target::Telegram];
    let failed = start(&feed, &vault, &["INFY.NS"], &told, &to).await;
    let why = not_sent(&failed.failed);
    assert_eq!(
        why,
        "the message about changed signals did not go out (webhook: the server answered 404). The \
         next start with `--tell-changes` sends it"
    );
    // The webhook refused it and Telegram took it.
    assert_eq!(told.messages().len(), 2);

    feed.now_ns += DAY_NS;
    let notes = start(&feed, &vault, &["INFY.NS"], &told, &to).await;
    let want = [
        "the changes were sent to webhook",
        "nothing new to tell telegram",
    ];
    assert_eq!(notes.notes, want);
    let messages = told.messages();
    assert_eq!(messages.len(), 1);
    // It keeps its day, although the rule holds the share by now.
    let text = messages[0]["message"].as_str().unwrap();
    assert!(text.contains(" ENTER on 5 Mar 2026: INFY.NS."), "{text}");
    start(&feed, &vault, &["INFY.NS"], &told, &to).await;
    assert_eq!(told.messages().len(), 0);
}

#[tokio::test]
async fn no_answer_is_told_once_until_there_is_one_again() {
    let vault = TempVault::new("told-none");
    let mut feed = a_day();
    let mut told = Told::new(&["200 OK"]).await;
    let to = [Target::Webhook];
    let mut texts = async |feed: &Feed| -> Vec<String> {
        start(feed, &vault, &["LT.NS"], &told, &to).await;
        let messages = told.messages().into_iter();
        messages
            .map(|m| m["message"].as_str().unwrap().to_string())
            .collect()
    };
    feed.down = vec!["LT.NS"];
    let first = texts(&feed).await;
    assert_eq!(first.len(), 1);
    let no_answer = " NO ANSWER for LT.NS: prices could not be ";
    assert!(first[0].contains(no_answer), "{first:?}");
    assert!(!first[0].contains("ENTER") && !first[0].contains("EXIT"));
    feed.now_ns += HOUR_NS;
    assert_eq!(texts(&feed).await.len(), 0);
    // An answer without a change is no message, and the next gap is a new one.
    feed.down.clear();
    assert_eq!(texts(&feed).await.len(), 0);
    feed.now_ns += DAY_NS;
    feed.down = vec!["LT.NS"];
    assert_eq!(texts(&feed).await.len(), 1);
}

#[tokio::test]
async fn a_late_no_answer_names_the_day_of_its_check() {
    let vault = TempVault::new("told-late-none");
    let mut feed = a_day();
    let mut told = Told::new(&["404 Gone", "200 OK"]).await;
    feed.down = vec!["LT.NS"];
    start(&feed, &vault, &["LT.NS"], &told, &[Target::Webhook]).await;
    let text = |messages: Vec<Value>| messages[0]["message"].as_str().unwrap().to_string();
    let first = text(told.messages());
    assert!(
        first.contains("NO ANSWER for LT.NS: ") && !first.contains("(check of"),
        "{first}"
    );
    feed.down.clear();
    feed.now_ns += DAY_NS;
    start(&feed, &vault, &["LT.NS"], &told, &[Target::Webhook]).await;
    let late = text(told.messages());
    assert!(late.contains(" (check of 5 Mar 2026)."), "{late}");
}

#[tokio::test]
async fn a_reason_does_not_name_the_folder_of_the_user() {
    let vault = TempVault::new("told-home");
    let feed = a_day();
    let mut rows = rows(&feed, &vault, RULE, &["SBIN.NS"]).await;
    let home = stockwise_types::folders::user_home().unwrap();
    rows[0].signal = Err(format!("cannot read {}/vault", home.display()));
    let log = SignalLog::open(&vault.0.join("signals.db")).unwrap();
    let news = news(&rows, &log, &rule(RULE)).unwrap();
    assert_eq!(
        news[0].answer,
        Answer::NoAnswer("cannot read ~/vault".into())
    );
}

#[tokio::test]
async fn a_signal_saved_without_the_option_is_told_on_the_same_day() {
    let vault = TempVault::new("told-after");
    let feed = a_day();
    let mut told = Told::new(&["200 OK"]).await;
    let mut rows = rows(&feed, &vault, RULE, &["INFY.NS"]).await;
    keep(
        &mut rows,
        &rule(RULE),
        &vault.0.join("signals.db"),
        feed.now_ns,
    );
    start(&feed, &vault, &["INFY.NS"], &told, &[Target::Slack]).await;
    let messages = told.messages();
    assert_eq!(messages.len(), 1);
    assert!(
        messages[0]["text"]
            .as_str()
            .unwrap()
            .contains("ENTER on 5 Mar 2026: INFY.NS")
    );
}

fn one(symbol: &str, answer: Answer, day: &str, since: &str) -> News {
    News {
        strategy: "my @rule\nfor all".into(),
        settings: "sma_cross fast=2 slow=3".into(),
        settings_hash: "abc".into(),
        instrument: symbol.parse().unwrap(),
        answer,
        day: Some(day.parse().unwrap()),
        since: Some(since.parse().unwrap()),
    }
}

#[test]
fn a_message_names_the_days_and_gives_no_advice() {
    let none = |symbol: &str| {
        one(
            symbol,
            Answer::NoAnswer("offline".into()),
            "2026-03-04",
            "2026-03-04",
        )
    };
    let news = [
        one("AAPL", Answer::Enter, "2026-03-04", "2026-03-04"),
        one("INFY.NS", Answer::Exit, "2026-03-05", "2026-03-03"),
        one("TCS.NS", Answer::Hold, "2026-03-05", "2026-03-02"),
        one("LT.NS", Answer::Out, "2026-03-05", "2026-03-03"),
        none("SBIN.NS"),
        none("ITC.NS"),
    ];
    let notice = message(&news.iter().collect::<Vec<_>>());
    assert_eq!(
        notice.message,
        "Signals of your rule my @rule for all. EXIT on 5 Mar 2026: INFY.NS (since 3 Mar 2026). ENTER on \
         4 Mar 2026: AAPL. Between two checks: TCS.NS bought on 2 Mar 2026, LT.NS sold on 3 Mar 2026. NO \
         ANSWER for SBIN.NS, ITC.NS: offline. This is the output of a rule you chose, not advice."
    );
}

#[test]
fn a_message_about_very_many_shares_fits_and_says_how_many_it_left_out() {
    let news: Vec<News> = (0..100)
        .map(|n| {
            one(
                &format!("LONGNAME{n}.NS"),
                Answer::Enter,
                "2026-03-05",
                "2026-03-05",
            )
        })
        .collect();
    let notice = message(&news.iter().collect::<Vec<_>>());
    assert!(
        notice.message.chars().count() <= MAX_NEWS_CHARS,
        "{}",
        notice.message
    );
    assert!(
        notice.message.contains(" and 60 more."),
        "{}",
        notice.message
    );
    assert!(notice.message.ends_with("not advice."));
    let changes = &notice
        .fields
        .iter()
        .find(|(name, _)| *name == "changes")
        .unwrap()
        .1;
    assert_eq!(changes.as_array().unwrap().len(), 100);
}

#[test]
fn a_long_message_never_loses_its_last_sentence() {
    let end = " This is the output of a rule you chose, not advice.";
    let reason = |n: usize| Answer::NoAnswer(format!("reason {n} {}", "long ".repeat(60)));
    // As many reasons as shares, beside an ENTER.
    let mut news = vec![one("INFY.NS", Answer::Enter, "2026-03-05", "2026-03-05")];
    news.extend((0..100).map(|n| one(&format!("S{n}.NS"), reason(n), "2026-03-04", "2026-03-04")));
    let text = message(&news.iter().collect::<Vec<_>>()).message;
    assert!(text.chars().count() <= MAX_NEWS_CHARS, "{text}");
    assert!(text.ends_with(end), "{text}");
    assert!(text.contains(" ENTER on 5 Mar 2026: INFY.NS."), "{text}");
    assert!(text.contains(" NO ANSWER for 90 more shares."), "{text}");

    // Changes of very many days, after a target was out of reach for months.
    let days = (0..100).map(|n| {
        let day = chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap() + chrono::Days::new(n);
        one("INFY.NS", Answer::Enter, &day.to_string(), &day.to_string())
    });
    let days: Vec<News> = days.collect();
    let text = message(&days.iter().collect::<Vec<_>>()).message;
    assert!(text.chars().count() <= MAX_NEWS_CHARS, "{text}");
    assert!(text.ends_with(&format!("…{end}")), "{text}");
}

#[tokio::test]
async fn a_long_message_arrives_whole() {
    let mut told = Told::new(&["200 OK"]).await;
    let news: Vec<News> = (0..60)
        .map(|n| {
            one(
                &format!("LONGNAME{n}.NS"),
                Answer::Enter,
                "2026-03-05",
                "2026-03-05",
            )
        })
        .collect();
    let notice = message(&news.iter().collect::<Vec<_>>());
    for target in [
        Target::Slack,
        Target::Discord,
        Target::Telegram,
        Target::Webhook,
    ] {
        told.courier
            .send(target, notice.clone(), "id")
            .await
            .unwrap();
        let body = &told.messages()[0];
        let text = ["text", "content"]
            .iter()
            .find_map(|key| body[key].as_str())
            .unwrap();
        assert!(
            text.contains("LONGNAME59.NS") && text.ends_with("not advice."),
            "{text}"
        );
    }
}

#[test]
fn a_target_is_needed_before_anything_is_downloaded() {
    let parsed = |names: &[&str]| {
        let names: Vec<String> = names.iter().map(ToString::to_string).collect();
        targets(&names).map_err(|e| e.to_string())
    };
    assert!(
        parsed(&[])
            .unwrap_err()
            .contains("`--tell-changes` needs a target")
    );
    assert!(
        parsed(&["pigeon"])
            .unwrap_err()
            .contains("cannot notify by `pigeon`")
    );
    assert!(parsed(&["pagerduty"]).unwrap_err().contains("PagerDuty"));
    let both = parsed(&["pagerduty", "slack", "slack"]).unwrap();
    assert_eq!(both, [Target::Slack]);
}

#[test]
fn it_needs_a_check_that_is_saved() {
    let line = [
        "stockwise",
        "signal",
        "check",
        "sma-cross",
        "--symbols",
        "AAPL",
        "--tell-changes",
    ];
    assert!(Cli::try_parse_from(line).is_ok());
    for other in [&["--no-log"][..], &["--from", "2024-01-01"]] {
        assert!(Cli::try_parse_from([&line[..], other].concat()).is_err());
    }
}
