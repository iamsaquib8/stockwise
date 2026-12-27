//! Saving signals, and `signal list`.

use super::*;
use crate::cli::signals::list::{self, Wanted};
use crate::cli::signals::log::{IS_OTHER_PERIOD, NOT_ASKED, keep, leave_out};
use crate::cli::signals::wanted;
use stockwise_engine::{LogEntry, SignalLog};
use stockwise_venues::backup::NOT_KEPT;

impl TempVault {
    fn log(&self) -> PathBuf {
        self.0.join("signals.db")
    }

    /// What is saved, newest first.
    fn saved(&self) -> Vec<LogEntry> {
        let log = SignalLog::open_existing(&self.log()).unwrap();
        log.map_or_else(Vec::new, |log| log.entries().unwrap())
    }

    fn answers(&self) -> Vec<(String, String, &'static str)> {
        let entries = self.saved().into_iter();
        entries
            .map(|e| {
                (
                    e.day.to_string(),
                    e.instrument.symbol().into(),
                    e.answer.word(),
                )
            })
            .collect()
    }
}

/// `signal check` of `symbols`, saved at the time of the feed.
async fn check_and_keep(feed: &Feed, vault: &TempVault, symbols: &[&str]) -> Vec<Row> {
    let mut rows = rows(feed, vault, RULE, symbols).await;
    keep(&mut rows, &rule(RULE), &vault.log(), feed.now_ns);
    rows
}

fn show(rows: &[Row]) -> String {
    output::human(rows, &rule(RULE), midnight(FROM))
}

fn everything() -> Wanted {
    Wanted {
        ids: Vec::new(),
        settings_hash: None,
        all: true,
    }
}

fn index() -> Vec<Bar> {
    ending("^NSEI", "2026-03-05", &[])
}

#[tokio::test]
async fn a_signal_is_saved_with_all_that_made_it() {
    let vault = TempVault::new("kept");
    let feed = Feed::new(NOW, &[ending("INFY.NS", "2026-03-05", &rising(0)), index()]);
    let rows = check_and_keep(&feed, &vault, &["NSE:INFY"]).await;
    assert_eq!(rows[0].saved, Some(Ok(Saved::New)));
    let day = "2026-03-05".parse().unwrap();
    let settings = "sma_cross fast=2 slow=3";
    let want = LogEntry {
        made_at_ns: at(NOW),
        day,
        since: Some(day),
        instrument: "INFY.NS".parse().unwrap(),
        currency: "INR".parse().unwrap(),
        answer: Answer::Enter,
        close: dec!(110),
        official_close: true,
        source: "yahoo".into(),
        strategy: "quick".into(),
        settings: settings.into(),
        settings_hash: rule(RULE).signal_settings().1,
        version: env!("CARGO_PKG_VERSION").into(),
    };
    assert_eq!(vault.saved(), [want]);
    let text = show(&rows);
    assert!(
        text.contains("\n  Saved      : in your signal log\n"),
        "{text}"
    );
}

#[tokio::test]
async fn a_signal_from_the_second_source_is_shown_and_not_saved() {
    let vault = TempVault::new("kept-source");
    let bars = [
        ending("INFY.NS", "2026-03-05", &rising(0)),
        ending("TCS.NS", "2026-03-05", &rising(0)),
        index(),
    ];
    let feed = Feed::new(NOW, &bars);
    let from_massive = |row: &mut Row| {
        row.instead = Some(stockwise_venues::Instead {
            symbol: row.id.to_string(),
            source: "massive".into(),
            instead_of: "yahoo".into(),
            reason: "Yahoo Finance could not be reached".into(),
            last_day: "2026-03-05".into(),
            starts: None,
        });
    };
    // When no other answer is left, there is not even a file.
    let mut one = rows(&feed, &vault, RULE, &["TCS.NS"]).await;
    from_massive(&mut one[0]);
    assert_eq!(keep(&mut one, &rule(RULE), &vault.log(), feed.now_ns), None);
    assert!(!vault.log().exists());

    let mut both = rows(&feed, &vault, RULE, &["INFY.NS", "TCS.NS"]).await;
    let tcs = both.iter_mut().find(|row| row.id.symbol() == "TCS.NS");
    from_massive(tcs.unwrap());
    assert_eq!(
        keep(&mut both, &rule(RULE), &vault.log(), feed.now_ns),
        None
    );
    let saved = vault.saved();
    assert_eq!(saved.len(), 1);
    assert_eq!(
        (saved[0].instrument.symbol(), saved[0].source.as_str()),
        ("INFY.NS", "yahoo")
    );
    let words = show(&both).split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        words.contains("Saved: 1 answer in your signal log."),
        "{words}"
    );
    assert!(words.contains(&format!("Not saved: {NOT_KEPT}")), "{words}");
    let json = output::json(&both, &rule(RULE), midnight(FROM));
    let tcs = json["shares"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["symbol"] == "AUTO:TCS.NS");
    assert_eq!(tcs.unwrap()["not_saved"], NOT_KEPT);
}

#[tokio::test]
async fn a_check_is_saved_once_a_day() {
    let vault = TempVault::new("once");
    let bars = [
        ending("INFY.NS", "2026-03-06", &rising(1)),
        ending("^NSEI", "2026-03-06", &[]),
    ];
    let mut feed = Feed::new(NOW, &bars);
    check_and_keep(&feed, &vault, &["INFY.NS"]).await;
    // The same finished day in the evening, under another name, and the same rule with another name and size.
    feed.now_ns += HOUR_NS;
    let again = check_and_keep(&feed, &vault, &["NSE:INFY"]).await;
    assert_eq!(again[0].saved, Some(Ok(Saved::Same)));
    let text = show(&again);
    let line = "\n  Saved      : in your signal log, by an earlier check\n";
    assert!(text.contains(line), "{text}");
    let renamed = rule("name = 'x'\nkind = 'sma_cross'\nsize = '5%'\nfast = 2\nslow = 3");
    let mut other = rows(&feed, &vault, RULE, &["INFY.NS"]).await;
    keep(&mut other, &renamed, &vault.log(), feed.now_ns);
    assert_eq!(other[0].saved, Some(Ok(Saved::Same)));
    let saved = vault.saved();
    assert_eq!(saved.len(), 1);
    assert_eq!(
        (saved[0].made_at_ns, saved[0].strategy.as_str()),
        (at(NOW), "quick")
    );

    feed.now_ns += DAY_NS;
    check_and_keep(&feed, &vault, &["INFY.NS"]).await;
    let infy = |day: &str, word| (day.to_string(), "INFY.NS".to_string(), word);
    let want = [infy("2026-03-06", "HOLD"), infy("2026-03-05", "ENTER")];
    assert_eq!(vault.answers(), want);
}

#[tokio::test]
async fn an_edited_rule_leaves_the_past_alone() {
    let vault = TempVault::new("edited");
    let feed = Feed::new(NOW, &[ending("INFY.NS", "2026-03-05", &rising(0)), index()]);
    check_and_keep(&feed, &vault, &["INFY.NS"]).await;
    let before = vault.saved();
    let edited = "name = 'quick'\nkind = 'sma_cross'\nsize = '10%'\nfast = 2\nslow = 4";
    let mut rows = rows(&feed, &vault, edited, &["INFY.NS"]).await;
    keep(&mut rows, &rule(edited), &vault.log(), feed.now_ns);
    assert_eq!(rows[0].saved, Some(Ok(Saved::New)));
    let after = vault.saved();
    assert_eq!(after.len(), 2);
    assert_eq!(after[1..], before);
    assert_eq!(after[0].settings, "sma_cross fast=2 slow=4");
    // Both have the same name, so the list tells them apart.
    let text = list::human(&after, &everything());
    assert!(text.contains("\n  quick: fast=2 slow=3\n"), "{text}");
    assert!(text.contains("\n  quick #2: fast=2 slow=4\n"), "{text}");
}

#[tokio::test]
async fn a_corrected_price_is_told_and_the_first_answer_stays() {
    let vault = TempVault::new("corrected");
    let shares = ["INFY.NS", "TCS.NS"];
    let bars = |infy: &[i64]| {
        let tcs = ending("TCS.NS", "2026-03-05", &[]);
        Feed::new(NOW, &[ending("INFY.NS", "2026-03-05", infy), tcs, index()])
    };
    check_and_keep(&bars(&[110]), &vault, &shares).await;
    // Another vault, because saved bars of a finished month are not asked for again.
    let other = TempVault::new("corrected-later");
    let mut rows = rows(&bars(&[90]), &other, RULE, &shares).await;
    keep(&mut rows, &rule(RULE), &vault.log(), at(NOW) + HOUR_NS);
    let first = Answer::Enter;
    let infy = rows
        .iter()
        .position(|row| row.id.symbol() == "INFY.NS")
        .unwrap();
    assert_eq!(rows[infy].saved, Some(Ok(Saved::Differs { first })));
    let why = "an earlier check of 5 Mar 2026 said ENTER, and your signal log keeps that";
    let text = show(&rows);
    assert!(text.contains(&format!("\n  INFY.NS: {why}")), "{text}");
    let card = show(&rows[infy..=infy]);
    assert!(card.starts_with("INFY.NS   OUT "), "{card}");
    let one_line = card.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(one_line.contains(&format!("Saved : {why}")), "{card}");
    let json = output::json(&rows, &rule(RULE), midnight(FROM));
    let share = &json["shares"][infy];
    assert_eq!(
        (&share["signal"], &share["saved"]),
        (&json!("out"), &json!("earlier"))
    );
    assert_eq!(share["saved_signal"], "enter");
    assert_eq!(vault.answers().len(), 2);
    assert!(vault.answers().iter().any(|(_, _, word)| *word == "ENTER"));
}

#[tokio::test]
async fn no_answer_is_not_saved_and_a_later_answer_is() {
    let vault = TempVault::new("unanswered");
    let mut feed = Feed::new(NOW, &[ending("INFY.NS", "2026-03-05", &rising(0)), index()]);
    feed.down = vec!["INFY.NS"];
    let rows = check_and_keep(&feed, &vault, &["INFY.NS"]).await;
    assert_eq!(rows[0].saved, None);
    let text = show(&rows);
    assert!(
        text.contains("NO ANSWER") && !text.contains("Saved"),
        "{text}"
    );
    assert!(!vault.log().exists());
    feed.down.clear();
    let rows = check_and_keep(&feed, &vault, &["INFY.NS"]).await;
    assert_eq!(rows[0].saved, Some(Ok(Saved::New)));
}

#[tokio::test]
async fn old_prices_make_no_signal_and_say_why() {
    let vault = TempVault::new("old-prices");
    let feed = Feed::new(
        "2026-03-20T12:00:00Z",
        &[ending("INFY.NS", "2026-03-05", &rising(0)), index()],
    );
    let rows = check_and_keep(&feed, &vault, &["INFY.NS"]).await;
    let want = "INFY.NS   NO ANSWER   the newest price is from 5 Mar 2026\n";
    assert_eq!(show(&rows), want);
    assert_eq!(vault.saved(), []);
}

#[tokio::test]
async fn what_is_not_saved_says_so() {
    let vault = TempVault::new("left-out");
    let bars = [
        ending("INFY.NS", "2026-03-05", &rising(0)),
        ending("TCS.NS", "2026-03-05", &[]),
        index(),
    ];
    let feed = Feed::new(NOW, &bars);
    for why in [IS_OTHER_PERIOD, NOT_ASKED] {
        let mut rows = rows(&feed, &vault, RULE, &["INFY.NS", "TCS.NS"]).await;
        leave_out(&mut rows, why);
        let text = show(&rows);
        assert!(text.contains(&format!("\n  Not saved: {why}\n")), "{text}");
        let card = show(&rows[..1]);
        assert!(
            card.contains(&format!("\n  Saved      : no, {why}\n")),
            "{card}"
        );
        let json = output::json(&rows, &rule(RULE), midnight(FROM));
        assert_eq!(json["shares"][0]["not_saved"], why);
        assert_eq!(json["shares"][0]["saved"], Value::Null);
    }
    assert!(!vault.log().exists());
}

#[tokio::test]
async fn a_log_that_cannot_be_used_still_shows_the_signals() {
    let vault = TempVault::new("no-log");
    let feed = Feed::new(NOW, &[ending("INFY.NS", "2026-03-05", &rising(0)), index()]);
    let folder = vault.0.join("folder");
    std::fs::create_dir(&folder).unwrap();
    let newer = vault.0.join("newer.db");
    let conn = rusqlite::Connection::open(&newer).unwrap();
    conn.execute_batch("PRAGMA user_version = 2;").unwrap();
    drop(conn);
    for path in [folder, newer] {
        let mut rows = rows(&feed, &vault, RULE, &["INFY.NS"]).await;
        let warned = keep(&mut rows, &rule(RULE), &path, feed.now_ns);
        assert!(warned.is_some_and(|w| w.contains("not saved")));
        let text = show(&rows);
        assert!(text.starts_with("INFY.NS   ENTER "), "{text}");
        let line = "\n  Saved      : no, your signal log could not be written\n";
        assert!(text.contains(line), "{text}");
    }
}

#[tokio::test]
async fn a_table_counts_what_it_saved() {
    let vault = TempVault::new("counts");
    let bars = [
        ending("INFY.NS", "2026-03-05", &rising(0)),
        ending("TCS.NS", "2026-03-05", &[]),
        ending("LT.NS", "2026-03-04", &[]),
        index(),
    ];
    let feed = Feed::new(NOW, &bars);
    let first = check_and_keep(&feed, &vault, &["INFY.NS", "LT.NS"]).await;
    let text = show(&first);
    assert!(
        text.contains("\n  Saved: 1 answer in your signal log.\n"),
        "{text}"
    );
    let second = check_and_keep(&feed, &vault, &["INFY.NS", "TCS.NS"]).await;
    let text = show(&second);
    let line = "\n  Saved: 2 answers in your signal log, 1 of them by an earlier check.\n";
    assert!(text.contains(line), "{text}");
}

/// In summer Sydney opens on the evening before in UTC, and in winter at midnight.
#[tokio::test]
async fn a_signal_in_sydney_has_the_day_of_the_exchange() {
    let vault = TempVault::new("sydney");
    let bhp: InstrumentId = "BHP.AX".parse().unwrap();
    let bhp = bhp.with_unit(QuoteUnit::from_feed("AUD").unwrap());
    let mut bars = series(&bhp, FIRST, "2026-03-05", &[]);
    let last = bars.last_mut().unwrap();
    assert_eq!(day_of(last.open_ts_ns), "2026-03-04");
    let price = Price::try_new(dec!(110)).unwrap();
    (last.open, last.high, last.low, last.close) = (price, price, price, price);
    let feed = Feed::new("2026-03-05T12:00:00Z", &[bars]);
    let rows = check_and_keep(&feed, &vault, &["BHP.AX"]).await;
    assert_eq!(rows[0].saved, Some(Ok(Saved::New)), "{}", show(&rows));
    let entry = &vault.saved()[0];
    let day = "2026-03-05".parse().unwrap();
    assert_eq!((entry.day, entry.since), (day, Some(day)));
    assert_eq!(entry.answer, Answer::Enter);
}

/// What was saved day by day is what the full test did, so nobody saw the future.
#[tokio::test]
async fn the_log_of_a_quarter_is_what_the_full_test_did() {
    let vault = TempVault::new("quarter");
    let closes: Vec<i64> = (0..60_i64).map(|n| 100 + (n * n * 7) % 23).collect();
    let bars = [
        ending("INFY.NS", "2026-03-31", &closes),
        ending("^NSEI", "2026-03-31", &[]),
    ];
    let mut feed = Feed::new("2026-03-31T12:00:00Z", &bars);
    let days: Vec<&Bar> = bars[0].iter().rev().take(40).rev().collect();
    let other = TempVault::new("quarter-full");
    let full = rows(&feed, &other, RULE, &["INFY.NS"]).await;
    let fills = &full[0].signal.as_ref().unwrap().result.fills;

    for bar in &days {
        feed.now_ns = bar.close_ts_ns + HOUR_NS;
        check_and_keep(&feed, &vault, &["INFY.NS"]).await;
    }
    let saved = vault.saved();
    assert_eq!(saved.len(), days.len());
    let mut acted = 0;
    for (entry, pair) in saved.iter().rev().zip(days.windows(2)) {
        assert_eq!(entry.day.to_string(), day_of(pair[0].open_ts_ns));
        let next = fills.iter().filter(|f| f.ts_ns == pair[1].open_ts_ns);
        let next: Vec<Side> = next.map(|f| f.side).collect();
        let want = match entry.answer {
            Answer::Enter => vec![Side::Buy],
            Answer::Exit => vec![Side::Sell],
            _ => vec![],
        };
        assert_eq!(next, want, "{}", entry.day);
        acted += next.len();
    }
    assert!(acted > 8, "{acted}");
}

fn list_of(line: &[&str]) -> anyhow::Result<Wanted> {
    let cli = Cli::try_parse_from([&["stockwise", "signal", "list"], line].concat())?;
    let Some(Command::Signal {
        action:
            SignalCommand::List {
                symbols,
                strategy,
                all,
            },
    }) = &cli.command
    else {
        panic!("{line:?}");
    };
    wanted(symbols, strategy.as_deref(), *all, None)
}

fn entry(symbol: &str, day: &str, answer: Answer) -> LogEntry {
    let (settings, settings_hash) = rule(RULE).signal_settings();
    LogEntry {
        made_at_ns: at(&format!("{day}T12:34:56Z")),
        day: day.parse().unwrap(),
        since: Some(day.parse().unwrap()),
        instrument: symbol.parse().unwrap(),
        currency: "INR".parse().unwrap(),
        answer,
        close: dec!(1234.500000001),
        official_close: true,
        source: "yahoo".into(),
        strategy: "quick".into(),
        settings,
        settings_hash,
        version: "0.9.0".into(),
    }
}

fn some_entries() -> Vec<LogEntry> {
    let mut waits = entry("TCS.NS", "2026-03-05", Answer::Exit);
    waits.since = Some("2026-03-03".parse().unwrap());
    waits.official_close = false;
    vec![
        waits,
        entry("INFY.NS", "2026-03-05", Answer::Hold),
        entry("INFY.NS", "2026-03-04", Answer::Enter),
        entry("INFY.NS", "2026-03-03", Answer::Out),
    ]
}

#[test]
fn the_list_shows_enter_and_exit_first_and_says_what_it_left_out() {
    let text = list::human(&some_entries(), &list_of(&[]).unwrap());
    assert_eq!(
        text,
        "  DAY         SHARE    SIGNAL                   CLOSE                      SAVED (UTC)       RULE
  5 Mar 2026  TCS.NS   EXIT, waits since 3 Mar  1234.5 INR (not official)  5 Mar 2026 12:34  quick
  4 Mar 2026  INFY.NS  ENTER                    1234.5 INR                 4 Mar 2026 12:34  quick

  quick: fast=2 slow=3
  Not shown: 2 checks that said HOLD or OUT. `--all` shows them.
  Output of rules you chose. Not advice.
"
    );
    let all = list::human(&some_entries(), &list_of(&["--all"]).unwrap());
    assert!(all.contains("HOLD") && all.contains("OUT"), "{all}");
    assert!(!all.contains("Not shown"), "{all}");
}

#[test]
fn a_list_is_narrowed_by_share_and_rule() {
    let vault = TempVault::new("narrow");
    let same = vault.0.join("same.toml");
    std::fs::write(&same, RULE.replace("quick", "renamed")).unwrap();
    let count = |line: &[&str]| {
        let json = list::json(&some_entries(), &list_of(line).unwrap());
        json["signals"].as_array().unwrap().len()
    };
    assert_eq!(count(&["--all"]), 4);
    assert_eq!(count(&["--all", "--symbols", "NSE:INFY"]), 3);
    assert_eq!(count(&["--symbols", "Infosys,TCS.NS"]), 2);
    assert_eq!(count(&["--strategy", same.to_str().unwrap()]), 2);
    assert_eq!(count(&["--strategy", "sma-cross"]), 0);
    // What is left out for its rule is not counted as a HOLD or OUT.
    let json = list::json(
        &some_entries(),
        &list_of(&["--strategy", "breakout"]).unwrap(),
    );
    assert_eq!(json["not_shown"], 0);
    let text = list::human(
        &some_entries(),
        &list_of(&["--strategy", "breakout"]).unwrap(),
    );
    let want = "No saved signal fits. A rule with a changed setting is another rule: without `--strategy` \
                you see all of them.";
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert_eq!(one_line, want);
}

#[test]
fn a_rule_keeps_its_number_when_an_older_day_is_saved_later() {
    let first = entry("INFY.NS", "2026-03-06", Answer::Enter);
    let mut second = entry("AAPL", "2026-03-05", Answer::Enter);
    second.made_at_ns = first.made_at_ns + 1;
    second.settings = "sma_cross fast=2 slow=4".into();
    second.settings_hash = "other".into();
    let text = list::human(&[first, second], &list_of(&[]).unwrap());
    assert!(text.contains("\n  quick: fast=2 slow=3\n"), "{text}");
    assert!(text.contains("\n  quick #2: fast=2 slow=4\n"), "{text}");
}

#[test]
fn an_empty_log_names_the_command_to_start_with() {
    let text = list::human(&[], &list_of(&[]).unwrap());
    assert_eq!(
        text,
        "No signals are saved yet. This makes and saves the first one:\n\n  \
         stockwise signal check sma-cross --symbols AAPL\n"
    );
    let json = list::json(&[], &list_of(&[]).unwrap());
    assert_eq!(json, json!({ "signals": [], "not_shown": 0 }));
    let only_out = [entry("INFY.NS", "2026-03-03", Answer::Out)];
    let text = list::human(&only_out, &list_of(&[]).unwrap());
    let want = "No ENTER or EXIT is saved.\n  Not shown: 1 check that said HOLD or OUT. `--all` shows it.\n";
    assert_eq!(text, want);
}

#[test]
fn list_json_and_csv_have_the_documented_keys() {
    let json = list::json(&some_entries(), &list_of(&[]).unwrap());
    assert_eq!(json["not_shown"], 2);
    assert_eq!(
        json["signals"][0],
        json!({
            "day": "2026-03-05",
            "symbol": "AUTO:TCS.NS",
            "signal": "exit",
            "since": "2026-03-03",
            "close": "1234.5",
            "currency": "INR",
            "official_close": false,
            "source": "yahoo",
            "made_at": "2026-03-05T12:34:56Z",
            "strategy": "quick",
            "settings": "sma_cross fast=2 slow=3",
            "settings_hash": rule(RULE).signal_settings().1,
            "version": "0.9.0",
        })
    );
    let mut entries = some_entries();
    entries.truncate(1);
    entries[0].strategy = "=a,b".into();
    let csv = list::csv(&entries, &list_of(&[]).unwrap());
    let hash = rule(RULE).signal_settings().1;
    assert_eq!(
        csv,
        format!(
            "day,symbol,signal,since,close,currency,official_close,source,made_at,strategy,settings,\
             settings_hash,version\n2026-03-05,AUTO:TCS.NS,exit,2026-03-03,1234.5,INR,false,yahoo,\
             2026-03-05T12:34:56Z,\"'=a,b\",sma_cross fast=2 slow=3,{hash},0.9.0\n"
        )
    );
    let header = list::csv(&[], &list_of(&[]).unwrap());
    assert_eq!(header.lines().count(), 1);
}
