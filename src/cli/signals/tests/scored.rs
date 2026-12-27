//! `signal score`.

use super::*;
use crate::cli::signals::list::Wanted;
use crate::cli::signals::scored::{self, Scores, scores};
use stockwise_engine::{LogEntry, Outcome, Verdict};

/// A log entry of the rule for the day of `bar`, saved an hour after its close.
fn entry(bar: &Bar, answer: Answer) -> LogEntry {
    let (settings, settings_hash) = rule(RULE).signal_settings();
    let day = day_of(bar.open_ts_ns).parse().unwrap();
    LogEntry {
        made_at_ns: bar.close_ts_ns + HOUR_NS,
        day,
        since: Some(day),
        instrument: bar.instrument.canonical(),
        currency: "INR".parse().unwrap(),
        answer,
        close: bar.close.as_decimal(),
        official_close: true,
        source: "yahoo".into(),
        strategy: "quick".into(),
        settings,
        settings_hash,
        version: "0.9.0".into(),
    }
}

fn all() -> Wanted {
    Wanted {
        ids: Vec::new(),
        settings_hash: None,
        all: true,
    }
}

async fn scored(feed: &Feed, vault: &TempVault, saved: &[LogEntry]) -> Scores {
    scores(feed, &vault.1, saved, &all(), PriceList::Usual, feed.now_ns).await
}

fn set(bar: &mut Bar, open: Decimal, close: Decimal) {
    (bar.open, bar.close) = (
        Price::try_new(open).unwrap(),
        Price::try_new(close).unwrap(),
    );
    bar.high = bar.open.max(bar.close);
    bar.low = bar.open.min(bar.close);
}

/// Shares and the index at 100, except INFY, which gains 10% on the day after bar 60 before the end,
/// and falls 5% on the day after bar 50 before the end. With the log of these days.
fn a_market() -> (Vec<Vec<Bar>>, Vec<LogEntry>) {
    let mut infy = days("INFY.NS", "2026-03-05");
    let at = |ago: usize| infy.len() - 1 - ago;
    let (first, enter, exit, late, last) = (at(70), at(60), at(50), at(10), at(0));
    set(&mut infy[enter + 1], dec!(100), dec!(110));
    for bar in &mut infy[enter + 2..=exit] {
        set(bar, dec!(110), dec!(110));
    }
    set(&mut infy[exit + 1], dec!(110), dec!(104.5));
    for bar in &mut infy[exit + 2..] {
        set(bar, dec!(104.5), dec!(104.5));
    }
    let log = vec![
        entry(&infy[last], Answer::Hold),
        entry(&infy[late], Answer::Enter),
        entry(&infy[exit], Answer::Exit),
        entry(&infy[enter], Answer::Enter),
        entry(&infy[first], Answer::Out),
    ];
    (vec![infy, days("^NSEI", "2026-03-05")], log)
}

#[tokio::test]
async fn the_score_shows_what_became_of_the_signals() {
    let vault = TempVault::new("score");
    let (bars, log) = a_market();
    let feed = Feed::new(NOW, &bars);
    let scores = scored(&feed, &vault, &log).await;
    let score = &scores.rules[0].score;
    // Bought at 100 and at 104.5 on its 20th day.
    let done = |n: usize| match &score.signals[n].outcome {
        Outcome::Done(turned) => (turned.return_pct * 1000.0).round() / 1000.0,
        other => panic!("{other:?}"),
    };
    assert_eq!(done(2), 4.5);
    assert_eq!(done(1), -5.0);
    assert_eq!(score.signals[0].outcome, Outcome::Waiting { days: 10 });
    let text = scored::human(&scores, &log, &all());
    assert_eq!(
        text,
        "\
quick fast=2 slow=3, checked on 5 days for 1 share

  20 trading days later  COUNT  AVERAGE  AGAINST THE INDEX
  After ENTER                1     4.5%  +4.5 points, ahead 1 of 1 time
  Ordinary days             50     0.0%  +0.0 points
  After EXIT                 1    -5.0%  -5.0 points, ahead 0 of 1 time

  Still waiting: 1 ENTER. They count when their 20 trading days are over; the oldest is at
                 day 10.
  Too few to judge: 1 finished ENTER signal, needs 30.

  Counted from the first open after the check to the close of the 20th trading day, before
  costs and with dividends. Ordinary days are all days since the first check of a share on
  which no ENTER began. The index is the Nifty 50 without dividends. Signals of the same
  weeks overlap, so the count proves less than it seems to.
  Output of rules you chose. Not advice.
"
    );
}

#[tokio::test]
async fn an_edited_rule_has_a_block_of_its_own() {
    let vault = TempVault::new("score-edited");
    let (bars, mut log) = a_market();
    let feed = Feed::new(NOW, &bars);
    let edited = rule("name = 'quick'\nkind = 'sma_cross'\nsize = '1'\nfast = 2\nslow = 4");
    let (settings, hash) = edited.signal_settings();
    (log[2].settings, log[2].settings_hash) = (settings, hash.clone());
    let two = scored(&feed, &vault, &log).await;
    // The rule with the newest check comes first.
    let text = scored::human(&two, &log, &all());
    let titles: Vec<&str> = text
        .lines()
        .filter(|l| l.contains(", checked on"))
        .collect();
    let want = [
        "quick fast=2 slow=3, checked on 4 days for 1 share",
        "quick #2 fast=2 slow=4, checked on 1 day for 1 share",
    ];
    assert_eq!(titles, want);
    assert!(two.rules[1].score.enter.is_none() && two.rules[1].score.exit.is_some());
    let only = Wanted {
        settings_hash: Some(hash),
        ..all()
    };
    let one = scores(&feed, &vault.1, &log, &only, PriceList::Usual, feed.now_ns).await;
    assert_eq!(one.rules.len(), 1);
    assert_eq!(one.rules[0].score.verdict, two.rules[1].score.verdict);
}

#[tokio::test]
async fn offline_uses_saved_prices_and_says_so() {
    let vault = TempVault::new("score-offline");
    let (bars, log) = a_market();
    let mut feed = Feed::new(NOW, &bars);
    let online = scored(&feed, &vault, &log).await;
    assert_eq!(online.not_updated, []);
    feed.now_ns += DAY_NS;
    feed.down = vec!["INFY.NS", "^NSEI"];
    let offline = scored(&feed, &vault, &log).await;
    assert_eq!(offline.rules[0].score, online.rules[0].score);
    let names: Vec<&str> = offline
        .not_updated
        .iter()
        .map(|(id, _)| id.symbol())
        .collect();
    assert_eq!(names, ["INFY.NS", "^NSEI"]);
    let why = scored::not_updated_text(&offline.not_updated).unwrap();
    let want = "the prices of INFY.NS, ^NSEI could not be updated (Yahoo Finance could not be reached), \
                so the score uses what is saved";
    assert_eq!(why, want);
    // Never loaded, so nothing is known: counted, named and in no average.
    let empty = TempVault::new("score-empty");
    let nothing = scored(&feed, &empty, &log).await;
    let score = &nothing.rules[0].score;
    assert!(score.signals.iter().all(|s| s.outcome == Outcome::NoPrice));
    let text = scored::human(&nothing, &log, &all());
    let line = "\n  Without a price: 2 ENTER and 1 EXIT (INFY.NS). They are in no average.\n";
    assert!(text.contains(line), "{text}");
}

#[tokio::test]
async fn a_share_that_left_the_market_is_named() {
    let vault = TempVault::new("score-gone");
    let (mut bars, log) = a_market();
    let last = bars[0].len();
    bars[0].truncate(last - 45);
    let feed = Feed::new(NOW, &bars);
    let scores = scored(&feed, &vault, &log[3..]).await;
    assert_eq!(scores.rules[0].score.signals[0].outcome, Outcome::NoPrice);
    let text = scored::human(&scores, &log, &all());
    assert!(
        text.contains("Without a price: 1 ENTER (INFY.NS)."),
        "{text}"
    );
}

#[tokio::test]
async fn a_close_that_is_not_official_waits() {
    let vault = TempVault::new("score-unofficial");
    let (mut bars, log) = a_market();
    // The 20th day after the ENTER of bar 60 before the end is the last one.
    let len = bars[0].len();
    bars[0].truncate(len - 40);
    bars[1].truncate(len - 40);
    let last = bars[0].pop().unwrap();
    let mut feed = Feed::new("2026-03-05T12:00:00Z", &bars);
    feed.now_ns = last.close_ts_ns + 2 * HOUR_NS;
    feed.unofficial = Some(last.clone());
    let log = &log[3..];
    let early = scored(&feed, &vault, log).await;
    let outcome = |scores: &Scores| scores.rules[0].score.signals[0].outcome.clone();
    assert_eq!(outcome(&early), Outcome::Waiting { days: 20 });
    feed.unofficial = None;
    feed.bars.push(last);
    feed.bars.sort_by_key(|bar| bar.open_ts_ns);
    // Another vault: by the real clock that day is long over, and is not asked for again.
    let other = TempVault::new("score-official");
    let later = scored(&feed, &other, log).await;
    assert!(matches!(outcome(&later), Outcome::Done(_)));
}

#[tokio::test]
async fn dividends_and_the_index_with_dividends_are_used() {
    let vault = TempVault::new("score-dividends");
    let aapl = days("AAPL", "2026-03-04");
    let bars = [
        aapl.clone(),
        days("^GSPC", "2026-03-04"),
        days("^SP500TR", "2026-03-04"),
    ];
    let mut feed = Feed::new("2026-03-05T12:00:00Z", &bars);
    let at = aapl.len() - 41;
    feed.dividends.push(Dividend {
        instrument: aapl[0].instrument.clone(),
        ex_ns: aapl[at + 5].open_ts_ns,
        amount: dec!(3),
    });
    let log = [entry(&aapl[at], Answer::Enter)];
    let scores = scored(&feed, &vault, &log).await;
    assert_eq!(
        scores.rules[0].score.enter.as_ref().unwrap().average_pct,
        3.0
    );
    let text = scored::human(&scores, &log, &all());
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        text.contains("The index is the S&P 500 with dividends."),
        "{text}"
    );
}

#[tokio::test]
async fn score_json_and_csv_have_the_documented_keys() {
    let vault = TempVault::new("score-json");
    let (bars, log) = a_market();
    let feed = Feed::new(NOW, &bars);
    let scores = scored(&feed, &vault, &log).await;
    let json = scored::json(&scores);
    let keys =
        |value: &Value| -> Vec<String> { value.as_object().unwrap().keys().cloned().collect() };
    assert_eq!(keys(&json), ["trading_days", "rules", "not_updated"]);
    assert_eq!(json["trading_days"], 20);
    let rule = &json["rules"][0];
    let want = [
        "strategy",
        "settings",
        "settings_hash",
        "days",
        "shares",
        "enter",
        "exit",
        "ordinary",
        "waiting",
        "no_price",
        "verdict",
        "points",
        "cost_points",
        "compared",
        "signals",
    ];
    assert_eq!(keys(rule), want);
    let group = [
        "count",
        "average_pct",
        "against_index",
        "with_index",
        "ahead",
    ];
    assert_eq!(keys(&rule["enter"]), group);
    assert_eq!(
        (&rule["waiting"], &rule["no_price"]),
        (&json!(1), &json!(0))
    );
    assert_eq!(
        (&rule["verdict"], &rule["compared"]),
        (&json!("too_few"), &json!(1))
    );
    assert_eq!(rule["points"], Value::Null);
    let signal = [
        "day",
        "symbol",
        "signal",
        "made_at",
        "status",
        "trading_days",
        "from",
        "to",
        "return_pct",
        "against_index",
    ];
    assert_eq!(keys(&rule["signals"][0]), signal);
    assert_eq!(rule["signals"][0]["status"], "waiting");
    assert_eq!(rule["signals"][0]["trading_days"], 10);
    assert_eq!(rule["signals"][2]["status"], "done");

    let csv = scored::csv(&scores);
    let lines: Vec<&str> = csv.lines().collect();
    assert_eq!(
        lines[0],
        format!("strategy,settings,settings_hash,{}", signal.join(","))
    );
    assert_eq!(lines.len(), 4);
    assert!(lines[1].ends_with(",waiting,10,,,,"), "{csv}");
    assert!(lines[3].ends_with(",4.5000,4.5000"), "{csv}");
}

#[test]
fn a_verdict_is_a_sentence() {
    let say = |verdict| scored::verdict_text(&verdict, 45);
    let better = |points, cost| say(Verdict::Better { points, cost });
    let not = |points, cost| say(Verdict::NotWorthTrading { points, cost });
    let few = |signals, days| say(Verdict::TooFew { signals, days });
    for (text, want) in [
        (
            better(1.14, 0.4),
            "Against the index, ENTER did 1.1 points better than ordinary days of the same shares, more than the 0.4 points \
             that buying and selling costs. This can still be luck.",
        ),
        (
            better(0.44, 0.41),
            "Against the index, ENTER did 0.44 points better than ordinary days of the same shares, more than the 0.41 points \
             that buying and selling costs. This can still be luck.",
        ),
        (
            better(0.404, 0.401),
            "Against the index, ENTER did 0.404 points better than ordinary days of the same shares, more \
             than the 0.401 points that buying and selling costs. This can still be luck.",
        ),
        (
            not(0.2, 0.4),
            "Against the index, ENTER did 0.2 points better than ordinary days of the same shares. Buying and selling costs \
             0.4 points, so it was not worth trading.",
        ),
        (
            not(-1.0, 0.4),
            "Against the index, ENTER did 1.0 points worse than ordinary days of the same shares. Buying and selling costs \
             another 0.4 points, so it was not worth trading.",
        ),
        (
            few(0, 0),
            "Too few to judge: 0 of 45 finished ENTER signals can be compared, needs 30.",
        ),
        (
            few(45, 3),
            "Too few to judge: the 45 finished ENTER signals began on 3 different days, needs 10.",
        ),
        (
            say(Verdict::NoIndex),
            "No index to compare with, so there is no verdict.",
        ),
    ] {
        assert_eq!(text, want);
    }
    let none = Verdict::TooFew {
        signals: 0,
        days: 0,
    };
    let want = "Too few to judge: no finished ENTER signal yet, needs 30.";
    assert_eq!(scored::verdict_text(&none, 0), want);
}

#[tokio::test]
async fn an_empty_log_says_how_to_start() {
    let vault = TempVault::new("score-none");
    let feed = Feed::new(NOW, &[]);
    let scores = scored(&feed, &vault, &[]).await;
    let text = scored::human(&scores, &[], &all());
    assert!(
        text.contains("stockwise signal check sma-cross --symbols AAPL"),
        "{text}"
    );
    let json = scored::json(&scores);
    assert_eq!(
        json,
        json!({ "trading_days": 20, "rules": [], "not_updated": [] })
    );
}
