//! The AI server gives the answers of the commands.

use super::*;
use crate::cli::signals::for_ai::{checked, score};
use crate::cli::signals::list::Wanted;
use crate::cli::signals::scored::{self, scores};
use stockwise_engine::SignalLog;

const SHARES: [&str; 3] = ["WIPRO.NS", "LT.NS", "SBIN.NS"];

/// WIPRO has the better record, LT a signal of today, and SBIN lacks the last day.
fn market() -> Feed {
    let bars = [
        ending("WIPRO.NS", "2026-03-05", &[110, 111, 190, 200, 150, 150]),
        ending("LT.NS", "2026-03-05", &rising(0)),
        ending("SBIN.NS", "2026-03-04", &[]),
        ending("^NSEI", "2026-03-05", &[]),
    ];
    Feed::new(NOW, &bars)
}

async fn answer(feed: &Feed, vault: &TempVault, save: Result<(), &'static str>) -> Value {
    let request = Request {
        spec: rule(RULE),
        ids: SHARES.map(|symbol| symbol.parse().unwrap()).to_vec(),
        file: None,
        from_ns: midnight(FROM),
    };
    let (log, clock) = (vault.0.join("signals.db"), || feed.now_ns);
    let log = save.map(|()| log.as_path());
    let charges = (
        PriceList::Usual,
        &stockwise_bus::holidays::ExtraDays::default(),
    );
    checked(feed, &vault.1, charges, &request, log, feed.now_ns, &clock).await
}

#[tokio::test]
async fn a_check_has_the_numbers_and_the_order_of_the_command() {
    let (feed, vault) = (market(), TempVault::new("ai-check"));
    let mut told = answer(&feed, &vault, Err("because the app asked not to")).await;
    let rows = rows(&feed, &vault, RULE, &SHARES).await;
    let command = output::json(&rows, &rule(RULE), midnight(FROM));
    for share in told["shares"].as_array_mut().unwrap() {
        let why = share["not_saved"].take();
        assert_eq!(why.is_string(), share["signal"] != "no_answer", "{share}");
    }
    for (key, value) in command.as_object().unwrap() {
        assert_eq!(told[key], *value, "{key}");
    }
    let shares = told["shares"].as_array().unwrap();
    let words: Vec<&str> = shares
        .iter()
        .map(|s| s["signal"].as_str().unwrap())
        .collect();
    assert_eq!(words, ["enter", "out", "no_answer"]);
    // The best record is not first.
    let record = |n: usize| shares[n]["return_pct"].as_f64().unwrap();
    assert!(record(1) > record(0));
    assert!(
        shares[2]["reason"]
            .as_str()
            .unwrap()
            .contains("no price for 5 Mar 2026")
    );
    assert!(told["limits_note"].as_str().unwrap().contains("[risk]"));
}

#[tokio::test]
async fn a_check_is_saved_once_or_not_at_all() {
    let (feed, vault) = (market(), TempVault::new("ai-saved"));
    let log = vault.0.join("signals.db");
    let count = || {
        let log = SignalLog::open_existing(&log).unwrap();
        log.map_or(0, |log| log.entries().unwrap().len())
    };
    answer(
        &feed,
        &vault,
        Err("because this app is connected for reading only"),
    )
    .await;
    assert!(!vault.0.join("signals.db").exists());
    for saved in ["new", "earlier"] {
        let told = answer(&feed, &vault, Ok(())).await;
        assert_eq!(told["shares"][0]["saved"], saved, "{told}");
        assert!(told["warning"].is_null());
        assert_eq!(count(), 2, "no answer is no signal");
    }
}

#[tokio::test]
async fn a_score_has_the_numbers_of_the_command_and_its_verdict_in_words() {
    let (feed, vault) = (market(), TempVault::new("ai-score"));
    answer(&feed, &vault, Ok(())).await;
    let log = SignalLog::open_existing(&vault.0.join("signals.db")).unwrap();
    let saved = log.unwrap().entries().unwrap();
    let all = Wanted {
        ids: Vec::new(),
        settings_hash: None,
        all: true,
    };
    let scores = scores(&feed, &vault.1, &saved, &all, PriceList::Usual, feed.now_ns).await;
    let (told, mut command) = (score(&scores), scored::json(&scores));
    let rule = command["rules"][0].as_object_mut().unwrap();
    // `signal list` has them.
    assert_eq!(rule.remove("signals").unwrap().as_array().unwrap().len(), 1);
    for (key, value) in rule.iter() {
        assert_eq!(told["rules"][0][key], *value, "{key}");
    }
    let verdict = told["rules"][0]["verdict_text"].as_str().unwrap();
    assert!(verdict.contains("Too few to judge"), "{verdict}");
    assert!(told["how"].as_str().unwrap().contains("before costs"));
}
