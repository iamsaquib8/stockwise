use super::paper_side::{judged, read};
use super::watch::{Run, Runs};
use super::*;
use crate::cli::config::WorkspaceConfig;
use crate::cli::pause::Pause;
use crate::cli::returns::tests::{Feed, day, folder, line, ns};
use crate::cli::run_days;
use crate::cli::run_log::{Line, RunLog, Seen, Settings, dir_beside};
use chrono::Days;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use stockwise_engine::verdict::Judged;
use stockwise_engine::{PaperBackplane, resolve_strategy_spec};
use stockwise_types::{Currency, Fill, InstrumentId, Money, Price, Qty, Side};

const NOW: &str = "2026-12-24";

fn fill(id: &str, symbol: &str, on: &str, side: Side, qty: Decimal, price: Decimal) -> Fill {
    let instrument: InstrumentId = symbol.parse().unwrap();
    Fill {
        client_order_id: format!("run-1700000000000000000-{id}"),
        venue_order_id: "paper".into(),
        fee: Money::new(dec!(1), instrument.infer_currency(Currency::USD)),
        instrument,
        side,
        fill_price: Price::try_new(price).unwrap(),
        fill_qty: Qty::new(qty),
        ts_ns: ns(day(on)),
    }
}

/// Two strategies in India and one in the United States. None of them trades on the days after.
fn fills() -> Vec<Fill> {
    let mut by_hand = fill(
        "x-1",
        "INFY.NS",
        "2025-02-03",
        Side::Buy,
        dec!(1),
        dec!(200),
    );
    by_hand.client_order_id = "cli-1700000000000000000".into();
    vec![
        fill(
            "sma-cross-1",
            "TCS.NS",
            "2025-02-03",
            Side::Buy,
            dec!(10),
            dec!(100),
        ),
        fill(
            "sma-cross-stop-2",
            "TCS.NS",
            "2025-09-01",
            Side::Sell,
            dec!(10),
            dec!(150),
        ),
        fill(
            "rsi-1",
            "INFY.NS",
            "2025-02-03",
            Side::Buy,
            dec!(2),
            dec!(200),
        ),
        fill("rsi-2", "AAPL", "2025-02-03", Side::Buy, dec!(3), dec!(100)),
        by_hand,
    ]
}

/// A start of `run` that was on every day from `from` to `to`, except `off`.
fn on(name: &str, symbols: &[&str], from: &str, to: &str, off: &[&str]) -> Run {
    let days = day(from).iter_days().take_while(|d| *d <= day(to));
    let days: BTreeSet<_> = days.filter(|d| off.iter().all(|o| day(o) != *d)).collect();
    let shares: BTreeSet<InstrumentId> = symbols.iter().map(|s| s.parse().unwrap()).collect();
    Run {
        name: name.into(),
        started: day(from),
        settings: "1d".into(),
        on: shares.iter().map(|s| (s.clone(), days.clone())).collect(),
        shares,
        filled: BTreeSet::new(),
    }
}

fn runs(runs: Vec<Run>) -> Runs {
    Runs {
        runs,
        ..Runs::default()
    }
}

fn facts() -> PaperFacts {
    PaperFacts {
        pauses: BTreeMap::new(),
        pauses_unknown: None,
        fills: fills(),
        runs: runs(vec![
            on("sma-cross", &["TCS.NS"], "2025-02-01", NOW, &[]),
            on("rsi", &["INFY.NS", "AAPL"], "2025-02-01", NOW, &[]),
        ]),
    }
}

async fn made(tag: &str, trades: &[Value], paper: PaperFacts, of: &str) -> Report {
    let holdings = folder(tag, trades);
    let report = build(
        &Feed::default(),
        &holdings,
        &[(None, &Ok(paper))],
        day(of),
        ns(day(NOW)),
        None,
    )
    .await;
    std::fs::remove_dir_all(&holdings).unwrap();
    report.unwrap()
}

fn real() -> Vec<Value> {
    vec![line("TCS.NS", "2025-01-01", "buy", "10", "1000")]
}

fn part<'a>(report: &'a Report, title: &str) -> &'a Part {
    let found = report.parts.iter().find(|p| p.title == title);
    found.unwrap_or_else(|| panic!("no {title}: {:?}", report.parts))
}

#[test]
fn the_last_finished_month_is_the_default() {
    let today = day("2026-01-15");
    assert_eq!(month(None, today).unwrap(), day("2025-12-01"));
    assert_eq!(month(Some("2025-02"), today).unwrap(), day("2025-02-01"));
    // The month that is not over yet can be asked for.
    assert_eq!(month(Some("2026-01"), today).unwrap(), day("2026-01-01"));
    for wrong in ["2026-02", "2025", "February", "2025-13"] {
        assert!(month(Some(wrong), today).is_err(), "{wrong}");
    }
}

#[test]
fn an_order_belongs_to_the_strategy_that_asked_for_it() {
    let known = ["trail-stop".to_string()].into();
    for (id, want) in [
        ("run-17-sma-cross-12", Some("sma-cross")),
        ("run-17-sma-cross-stop-3", Some("sma-cross")),
        ("run-17-my 2nd rule-7", Some("my 2nd rule")),
        // A name can end like the mark of a stop.
        ("run-17-trail-stop-3", Some("trail-stop")),
        ("run-17-trail-stop-stop-3", Some("trail-stop")),
        ("cli-17", None),
        ("mcp-17-1", None),
        ("run-17-odd", None),
    ] {
        assert_eq!(strategy_of(id, &known), want, "{id}");
    }
}

#[tokio::test]
async fn real_and_paper_money_stand_apart_and_are_never_added() {
    let report = made("apart", &real(), facts(), "2026-11-01").await;
    let kinds: Vec<_> = report.parts.iter().map(|p| p.kind).collect();
    assert_eq!(kinds, [Kind::Real, Kind::Paper, Kind::Paper, Kind::Paper]);
    let out = json(&report, false);
    assert_eq!(out["month"], "2026-11");
    assert_eq!(out["real"]["profit"], "500.00");
    assert_eq!(out["paper"].as_array().unwrap().len(), 3);
    assert_eq!(out["real"]["money"], "real");
    assert_eq!(out["paper"][0]["money"], "paper");
    // 500 of real and 498 of paper money.
    for shown in [text::text(&report), page::page(&report), out.to_string()] {
        assert!(!shown.contains("998"), "{shown}");
    }
    let shown = text::text(&report);
    let (real, paper) = (shown.find("REAL MONEY"), shown.find("PAPER MONEY"));
    assert!(real.unwrap() < paper.unwrap(), "{shown}");
    assert!(shown.contains("November 2026"), "{shown}");
}

#[tokio::test]
async fn each_strategy_has_its_own_money_and_its_own_index() {
    let report = made("own", &real(), facts(), "2026-11-01").await;
    let sma = part(&report, "sma-cross");
    // 1,001 with the charge, sold for 1,499.
    assert_eq!(sma.json["set_aside"], "1001.00");
    assert_eq!(sma.json["profit"], "498.00");
    assert_eq!(sma.json["index"]["symbol"], "NIFTYBEES.NS");
    // The fund rose by a fifth.
    assert_eq!(sma.json["index"]["profit"], "200.20");
    assert_eq!(part(&report, "rsi (INR)").json["set_aside"], "401.00");
    let us = part(&report, "rsi (USD)");
    assert_eq!(us.json["index"]["symbol"], "^SP500TR");
    assert_eq!(us.json["index"]["profit"], "30.10");
    assert_eq!(us.json["currency"], "USD");
    assert!(
        us.so_far
            .as_ref()
            .unwrap()
            .contains("S&P 500 with dividends")
    );
}

#[tokio::test]
async fn it_tells_the_month_and_the_whole_time_apart() {
    // The share and the fund rise on 2 June 2025.
    let report = made("june", &real(), facts(), "2025-06-01").await;
    let shares = part(&report, "Your shares");
    assert_eq!(shares.rows[0].label, "June 2025");
    assert_eq!(shares.rows[0].own, "+500.00 (+50.0%)");
    assert_eq!(shares.rows[0].index, "+20.0%");
    assert_eq!(shares.json["month"]["profit"], "500.00");
    let later = made("july", &real(), PaperFacts::default(), "2025-07-01").await;
    assert_eq!(part(&later, "Your shares").rows[0].own, "+0.00 (+0.0%)");
}

#[tokio::test]
async fn days_on_which_a_strategy_was_off_are_named() {
    let mut paper = facts();
    let off = ["2026-11-10", "2026-11-11", "2026-10-01"];
    paper.runs = runs(vec![on("sma-cross", &["TCS.NS"], "2025-02-01", NOW, &off)]);
    let missed = [("TCS.NS".parse().unwrap(), [day("2026-11-12")].into())];
    paper.runs.missed.insert("sma-cross".into(), missed.into());
    let report = made("off", &real(), paper, "2026-11-01").await;
    let sma = part(&report, "sma-cross");
    let unsure = sma.unsure.join("\n");
    assert!(
        unsure.contains("3 of 30 market days in November 2026"),
        "{unsure}"
    );
    assert!(
        unsure.contains("2026-11-10, 2026-11-11, 2026-11-12"),
        "{unsure}"
    );
    assert!(!unsure.contains("2026-10-01"), "{unsure}");
    assert_eq!(
        sma.json["days_off"],
        json!(["2026-11-10", "2026-11-11", "2026-11-12"])
    );
    assert_eq!(sma.json["days_off_since_start"], 4);
    let unknown = part(&report, "rsi (INR)").unsure.join("\n");
    assert!(unknown.contains("not known on which days"), "{unknown}");
}

#[tokio::test]
async fn each_share_has_its_own_days() {
    // Two programs with the same strategy. The one for the American share was off all November.
    let mut paper = facts();
    let november: Vec<String> = (0..30)
        .map(|n| (day("2026-11-01") + Days::new(n)).to_string())
        .collect();
    let november: Vec<&str> = november.iter().map(String::as_str).collect();
    paper.runs = runs(vec![
        on("rsi", &["INFY.NS"], "2025-02-01", NOW, &[]),
        on("rsi", &["AAPL"], "2025-02-01", NOW, &november),
    ]);
    let report = made("shares", &real(), paper, "2026-11-01").await;
    assert_eq!(part(&report, "rsi (INR)").json["days_off"], json!([]));
    let us = part(&report, "rsi (USD)");
    assert_eq!(us.json["days_off"].as_array().unwrap().len(), 30);
}

#[tokio::test]
async fn days_between_a_start_and_the_first_day_on_count_as_off() {
    let mut paper = facts();
    paper.fills = vec![fill(
        "late-1",
        "TCS.NS",
        "2026-12-03",
        Side::Buy,
        dec!(1),
        dec!(150),
    )];
    let mut run = on("late", &["TCS.NS"], "2026-12-01", NOW, &[]);
    run.started = day("2026-11-02");
    paper.runs = runs(vec![run]);
    let report = made("late", &real(), paper, "2026-12-01").await;
    let late = part(&report, "late");
    // From 3 to 30 November.
    assert_eq!(late.json["days_off_since_start"], 28);
    assert_eq!(late.json["from"], "2026-11-03");
}

#[tokio::test]
async fn runs_of_an_account_that_was_removed_do_not_count() {
    let mut paper = facts();
    paper.fills = vec![fill(
        "new-1",
        "TCS.NS",
        "2026-10-05",
        Side::Buy,
        dec!(1),
        dec!(150),
    )];
    let mut lost = on("new", &["TCS.NS"], "2026-03-01", "2026-04-30", &[]);
    lost.filled.insert("run-1-new-1".into());
    // Nothing of this one filled, but it is older than the lost one.
    let older = on("new", &["TCS.NS"], "2026-01-01", "2026-02-28", &[]);
    let now = on("new", &["TCS.NS"], "2026-10-01", NOW, &[]);
    paper.runs = runs(vec![older, lost, now]);
    paper.forget_lost_runs();
    let report = made("removed", &real(), paper, "2026-11-01").await;
    assert_eq!(part(&report, "new").json["from"], "2026-10-01");
}

#[tokio::test]
async fn shares_that_someone_else_sold_are_left_out() {
    let mut paper = facts();
    let mut by_hand = fill(
        "x-1",
        "TCS.NS",
        "2025-07-01",
        Side::Sell,
        dec!(10),
        dec!(150),
    );
    by_hand.client_order_id = "cli-1700000000000000001".into();
    // After the buy of `sma-cross`, and before its own sale.
    paper.fills.insert(1, by_hand);
    let report = made("shared", &real(), paper, "2026-11-01").await;
    let sma = part(&report, "sma-cross");
    assert!(
        sma.unsure
            .join("\n")
            .contains("another strategy or an order of yours"),
        "{sma:?}"
    );
    assert_eq!(sma.json["profit"], Value::Null);
    assert_eq!(sma.verdict, Verdict::TooEarly);
    // What nobody else touched is measured as before.
    assert_eq!(part(&report, "rsi (INR)").json["set_aside"], "401.00");
}

#[tokio::test]
async fn an_order_that_was_booked_late_counts_by_its_date_as_well() {
    // A waiting order can fill later, from a price of an earlier day. Then the account and the calendar differ.
    let mut sold = fill(
        "x-1",
        "TCS.NS",
        "2025-07-01",
        Side::Sell,
        dec!(10),
        dec!(150),
    );
    sold.client_order_id = "cli-1700000000000000001".into();
    for place in [0, 5] {
        let mut paper = facts();
        paper.fills.insert(place, sold.clone());
        let report = made(&format!("late{place}"), &real(), paper, "2026-11-01").await;
        assert_eq!(
            part(&report, "sma-cross").json["profit"],
            Value::Null,
            "{place}"
        );
    }
    // And the money goes round by date: the sale of one day pays for the buy of the next.
    let mut paper = facts();
    paper.fills = vec![
        fill(
            "late-3",
            "INFY.NS",
            "2025-09-02",
            Side::Buy,
            dec!(5),
            dec!(200),
        ),
        fill(
            "late-1",
            "TCS.NS",
            "2025-07-01",
            Side::Buy,
            dec!(10),
            dec!(150),
        ),
        fill(
            "late-2",
            "TCS.NS",
            "2025-09-01",
            Side::Sell,
            dec!(10),
            dec!(150),
        ),
    ];
    let report = made("late-money", &real(), paper, "2026-11-01").await;
    assert_eq!(part(&report, "late").json["set_aside"], "1501.00");
}

#[tokio::test]
async fn new_settings_are_named() {
    let mut paper = facts();
    let mut second = on("sma-cross", &["TCS.NS"], "2026-06-01", NOW, &[]);
    second.settings = "1d, larger".into();
    paper.runs.runs.push(second);
    let report = made("settings", &real(), paper, "2026-11-01").await;
    let unsure = part(&report, "sma-cross").unsure.join("\n");
    assert!(unsure.contains("settings changed"), "{unsure}");
}

#[test]
fn a_strategy_that_was_off_too_often_or_changed_gets_no_verdict() {
    for clear in [Verdict::Ahead, Verdict::Behind] {
        let known = Judged {
            verdict: clear,
            why: "made up".into(),
        };
        let of = |days, changed| judged(&known, days, changed).verdict;
        assert_eq!(of(Some((90, 10)), false), clear);
        assert_eq!(of(Some((89, 11)), false), Verdict::TooEarly);
        assert_eq!(of(None, false), Verdict::TooEarly);
        assert_eq!(of(Some((100, 0)), true), Verdict::TooEarly);
    }
    // What is too early anyway keeps its reason.
    let early = Judged {
        verdict: Verdict::TooEarly,
        why: "2 months".into(),
    };
    assert_eq!(judged(&early, None, true).why, "2 months");
}

#[tokio::test]
async fn a_month_is_over_when_its_last_day_has_ended_in_new_york_too() {
    // 19:00 in UTC on the last day of November: December in India, afternoon in New York.
    let afternoon = ns(day("2026-11-30")) + 15 * 3_600 * 1_000_000_000;
    let holdings = folder("over", &real());
    let facts = Ok(facts());
    let mut over = Vec::new();
    for now in [afternoon, afternoon + 6 * 3_600 * 1_000_000_000] {
        let report = build(
            &Feed::default(),
            &holdings,
            &[(None, &facts)],
            day("2026-11-01"),
            now,
            None,
        )
        .await;
        over.push(report.unwrap().over);
    }
    std::fs::remove_dir_all(&holdings).unwrap();
    assert_eq!(over, [false, true]);
}

#[tokio::test]
async fn early_in_a_month_there_is_no_result_of_the_month_before_in_its_place() {
    let feed = Feed {
        until: "2026-11-30",
        ..Feed::default()
    };
    let mut paper = facts();
    paper.fills.push(fill(
        "sma-cross-9",
        "TCS.NS",
        "2026-12-01",
        Side::Buy,
        dec!(1),
        dec!(150),
    ));
    paper.fills.push(fill(
        "newest-1",
        "TCS.NS",
        "2026-12-01",
        Side::Buy,
        dec!(1),
        dec!(150),
    ));
    let holdings = folder("first", &real());
    let now = ns(day("2026-12-01"));
    let report = build(
        &feed,
        &holdings,
        &[(None, &Ok(paper))],
        day("2026-12-01"),
        now,
        None,
    )
    .await
    .unwrap();
    std::fs::remove_dir_all(&holdings).unwrap();
    for title in ["Your shares", "sma-cross"] {
        let row = &part(&report, title).rows[0];
        assert_eq!(row.label, "December 2026 so far");
        assert_eq!(row.own, "no closing price yet", "{title}");
        assert_eq!(part(&report, title).json["month"], Value::Null);
    }
    let later = part(&report, "sma-cross").unsure.join("\n");
    assert!(later.contains("1 trade after 30 November 2026"), "{later}");
    let newest = part(&report, "newest").empty.as_ref().unwrap();
    assert!(newest.contains("no closing price"), "{newest}");
}

#[tokio::test]
async fn a_share_that_is_gone_does_not_stop_the_page() {
    let paper = PaperFacts {
        pauses: BTreeMap::new(),
        pauses_unknown: None,
        fills: vec![fill(
            "lost-1",
            "GONE.NS",
            "2025-02-03",
            Side::Buy,
            dec!(1),
            dec!(10),
        )],
        ..PaperFacts::default()
    };
    let trades = [line("GONE.NS", "2025-01-01", "buy", "1", "100")];
    let report = made("gone", &trades, paper, "2026-11-01").await;
    let shown = text::text(&report);
    assert!(
        shown.contains("GONE.NS") && !shown.contains("0.00"),
        "{shown}"
    );
    assert_eq!(part(&report, "lost").json["profit"], Value::Null);
    assert!(!report.outage);
}

#[tokio::test]
async fn with_nothing_to_report_it_says_how_to_begin() {
    let nothing = std::env::temp_dir().join(format!("sw-month-none-{}", std::process::id()));
    let facts = Ok(PaperFacts::default());
    let report = build(
        &Feed::default(),
        &nothing,
        &[(None, &facts)],
        day("2026-11-01"),
        ns(day(NOW)),
        None,
    )
    .await;
    let shown = text::text(&report.unwrap());
    assert!(shown.contains("stockwise holdings trades"), "{shown}");
    assert!(shown.contains("stockwise run"), "{shown}");

    let early = made("early", &real(), PaperFacts::default(), "2024-11-01").await;
    let real = part(&early, "Your shares");
    assert!(
        real.empty.as_ref().unwrap().contains("2025-01-01"),
        "{real:?}"
    );

    let broken = Err(anyhow::anyhow!("the account is damaged"));
    let report = build(
        &Feed::default(),
        &nothing,
        &[(None, &broken)],
        day("2026-11-01"),
        ns(day(NOW)),
        None,
    )
    .await;
    assert!(text::text(&report.unwrap()).contains("the account is damaged"));
}

#[tokio::test]
async fn a_strategy_that_waits_for_its_first_trade_is_there() {
    let paper = PaperFacts {
        pauses: BTreeMap::new(),
        pauses_unknown: None,
        fills: Vec::new(),
        runs: runs(vec![on("patient", &["TCS.NS"], "2026-11-20", NOW, &[])]),
    };
    let report = made("patient", &real(), paper, "2026-11-01").await;
    let patient = part(&report, "patient");
    assert!(
        patient.empty.as_ref().unwrap().contains("no trade"),
        "{patient:?}"
    );
}

#[tokio::test]
async fn the_page_is_private_and_loads_nothing() {
    let mut paper = facts();
    for fill in &mut paper.fills {
        fill.client_order_id = fill.client_order_id.replace("sma-cross", "<b>&\"x");
    }
    let report = made("page", &real(), paper, "2026-11-01").await;
    let folder = std::env::temp_dir().join(format!("sw-month-page-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    let path = folder.join("2026-11.html");
    assert_eq!(
        save(&report, &folder, None).unwrap(),
        Saved::Written(path.clone())
    );
    let page = std::fs::read_to_string(&path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&path), mode(&folder)), (0o600, 0o700));
    }
    // The same month again replaces the page and leaves nothing beside it.
    save(&report, &folder, None).unwrap();
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
    std::fs::remove_dir_all(&folder).unwrap();

    assert!(page.contains("default-src 'none'"), "{page}");
    for loads in ["<script", "src=", "<link", "@import", "url(", "<b>&"] {
        assert!(!page.contains(loads), "`{loads}` in:\n{page}");
    }
    assert!(page.contains("&lt;b&gt;&amp;&quot;x"), "{page}");
    for part in [
        "Real money",
        "Paper money",
        "too early to tell",
        "November 2026",
    ] {
        assert!(page.contains(part), "no `{part}` in:\n{page}");
    }
}

#[tokio::test]
async fn a_failed_download_does_not_replace_a_good_page() {
    let folder = std::env::temp_dir().join(format!("sw-month-keep-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    let path = folder.join("2026-11.html");
    let mut report = made("keep", &real(), facts(), "2026-11-01").await;
    // Without a page yet, a worse one is better than none, and the next one replaces it.
    report.outage = true;
    assert_eq!(
        save(&report, &folder, None).unwrap(),
        Saved::Written(path.clone())
    );
    assert_eq!(
        save(&report, &folder, None).unwrap(),
        Saved::Written(path.clone())
    );
    report.outage = false;
    save(&report, &folder, None).unwrap();
    let good = std::fs::read_to_string(&path).unwrap();
    report.outage = true;
    report.parts.truncate(1);
    assert_eq!(
        save(&report, &folder, None).unwrap(),
        Saved::Kept(path.clone())
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), good);
    std::fs::remove_dir_all(&folder).unwrap();
}

#[tokio::test]
async fn an_outage_is_known_to_the_report() {
    let holdings = folder("outage", &real());
    let feed = Feed {
        slow: Some("NIFTYBEES.NS"),
        ..Feed::default()
    };
    let facts = Ok(PaperFacts::default());
    let now = ns(day(NOW));
    let report = build(
        &feed,
        &holdings,
        &[(None, &facts)],
        day("2026-11-01"),
        now,
        None,
    )
    .await
    .unwrap();
    let locked = Err(anyhow::anyhow!("locked"));
    let second = build(
        &Feed::default(),
        &holdings,
        &[(None, &locked)],
        day("2026-11-01"),
        now,
        None,
    )
    .await;
    std::fs::remove_dir_all(&holdings).unwrap();
    assert!(report.outage && second.unwrap().outage);
}

/// A report with one paper strategy in INFY.NS and real shares in TCS.NS, without a connection for `slow`.
async fn half(tag: &str, slow: &'static str) -> Report {
    let holdings = folder(tag, &real());
    let feed = Feed {
        slow: Some(slow),
        ..Feed::default()
    };
    let paper = PaperFacts {
        pauses: BTreeMap::new(),
        pauses_unknown: None,
        fills: vec![fill(
            "rsi-1",
            "INFY.NS",
            "2025-02-03",
            Side::Buy,
            dec!(2),
            dec!(200),
        )],
        runs: runs(vec![on("rsi", &["INFY.NS"], "2025-02-01", NOW, &[])]),
    };
    let report = build(
        &feed,
        &holdings,
        &[(None, &Ok(paper))],
        day("2026-11-01"),
        ns(day(NOW)),
        None,
    )
    .await;
    std::fs::remove_dir_all(&holdings).unwrap();
    report.unwrap()
}

#[tokio::test]
async fn paper_strategies_without_prices_leave_the_real_shares_on_the_page() {
    let report = half("no-paper", "INFY.NS").await;
    assert_eq!(part(&report, "Your shares").json["profit"], "500.00");
    let paper = part(&report, "Paper strategies").empty.as_ref().unwrap();
    assert!(
        paper.contains("could not be loaded") && paper.contains("no connection"),
        "{paper}"
    );
    assert!(report.outage);
}

#[tokio::test]
async fn real_shares_without_prices_leave_the_paper_strategies_on_the_page() {
    let report = half("no-real", "TCS.NS").await;
    let real = part(&report, "Your shares").empty.as_ref().unwrap();
    assert!(
        real.contains("could not be loaded") && real.contains("no connection"),
        "{real}"
    );
    assert_eq!(part(&report, "rsi").json["set_aside"], "401.00");
    assert!(report.outage);
}

#[tokio::test]
async fn without_any_prices_there_is_an_error_and_no_page() {
    let feed = Feed {
        down: true,
        ..Feed::default()
    };
    let now = ns(day(NOW));
    let holdings = folder("all-down", &real());
    let nothing = holdings.join("none");
    for from in [&holdings, &nothing] {
        let report = build(
            &feed,
            from,
            &[(None, &Ok(facts()))],
            day("2026-11-01"),
            now,
            None,
        )
        .await;
        let err = format!("{:#}", report.err().unwrap());
        assert!(err.contains("no connection"), "{err}");
    }
    std::fs::remove_dir_all(&holdings).unwrap();
}

#[tokio::test]
async fn a_split_does_not_look_like_a_sale_of_somebody_elses_shares() {
    // One old share for 1,000 is ten new ones for 100. Somebody else holds the share as well and never sells.
    let holdings = folder("split-shared", &real());
    let feed = Feed {
        split: Some(("TCS.NS", "2025-03-03", 10)),
        ..Feed::default()
    };
    let mut by_hand = fill(
        "x-1",
        "TCS.NS",
        "2025-02-03",
        Side::Buy,
        dec!(1),
        dec!(1000),
    );
    by_hand.client_order_id = "cli-1700000000000000001".into();
    let paper = PaperFacts {
        pauses: BTreeMap::new(),
        pauses_unknown: None,
        fills: vec![
            by_hand,
            fill(
                "sma-1",
                "TCS.NS",
                "2025-02-03",
                Side::Buy,
                dec!(1),
                dec!(1000),
            ),
            fill(
                "sma-2",
                "TCS.NS",
                "2025-09-01",
                Side::Sell,
                dec!(10),
                dec!(150),
            ),
        ],
        runs: runs(vec![on("sma", &["TCS.NS"], "2025-02-01", NOW, &[])]),
    };
    let report = build(
        &feed,
        &holdings,
        &[(None, &Ok(paper))],
        day("2026-11-01"),
        ns(day(NOW)),
        None,
    )
    .await;
    std::fs::remove_dir_all(&holdings).unwrap();
    let report = report.unwrap();
    // 1,001 in and 1,499 out.
    assert_eq!(part(&report, "sma").json["profit"], "498.00");
}

#[tokio::test]
async fn it_gives_no_advice_and_no_promise() {
    let report = made("advice", &real(), facts(), "2026-11-01").await;
    for shown in [text::text(&report), page::page(&report)] {
        assert!(shown.contains("record of the past"), "{shown}");
        for word in ["should", "will earn", "expect", "recommend", "guarantee"] {
            assert!(!shown.contains(word), "`{word}` in:\n{shown}");
        }
    }
}

#[tokio::test]
async fn the_account_and_the_notes_of_run_are_only_read() {
    let folder = std::env::temp_dir().join(format!("sw-month-read-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let account = folder.join("paper.db");
    assert!(read(&account).unwrap().fills.is_empty());
    assert!(!account.exists());
    drop(PaperBackplane::open(&account).unwrap());

    // Written by `run` itself.
    let ids: Vec<InstrumentId> = ["TCS.NS", "INFY.NS"].map(|s| s.parse().unwrap()).into();
    let spec = resolve_strategy_spec("sma-cross", Qty::new(dec!(1))).unwrap();
    let spec = spec.with_symbols(&ids);
    let start = |on: &str, filled: Option<&str>| {
        let risk = WorkspaceConfig::default().risk;
        let kept = Settings::of(ns(day(on)), "sma-cross", None, None, &spec, "1d", risk);
        let log = RunLog::start(&dir_beside(&account), kept).unwrap();
        for (id, on, traded) in [
            (&ids[0], "2026-11-03", true),
            (&ids[1], "2026-11-03", true),
            (&ids[0], "2026-11-04", false),
            (&ids[1], "2026-11-04", true),
        ] {
            log.add(&Line::Bar(Seen {
                symbol: id.to_string(),
                open_ns: ns(day(on)),
                close_ns: ns(day(on)) + 1,
                traded,
                orders: Vec::new(),
            }));
        }
        if let Some(id) = filled {
            log.add(&Line::Filled { id: id.into() });
        }
    };
    start("2026-11-02", None);
    let late = run_days::Days::claim(&run_days::dir_beside(&account), "sma-cross", &ids);
    let late = late.unwrap().unwrap();
    late.change(|saved| {
        let share = saved.shares.entry(run_days::key(&ids[0])).or_default();
        share.missed.push("2026-11-04".into());
    })
    .unwrap();
    let count = || std::fs::read_dir(folder.join("run-days")).unwrap().count();
    let locks = count();
    let before = std::fs::metadata(&account).unwrap().modified().unwrap();
    let facts = read(&account).unwrap();
    assert_eq!(
        std::fs::metadata(&account).unwrap().modified().unwrap(),
        before
    );
    let locks_after = count();
    // A fill that is not in this account belongs to an older one.
    start("2026-11-05", Some("run-1-sma-cross-1"));
    let lost = read(&account).unwrap();
    std::fs::remove_dir_all(&folder).unwrap();

    let [run] = &facts.runs.runs[..] else {
        panic!("{:?}", facts.runs);
    };
    assert_eq!(
        (run.name.as_str(), run.started),
        ("sma-cross", day("2026-11-02"))
    );
    assert_eq!(run.shares, ids.iter().cloned().collect());
    assert_eq!(run.on[&ids[0]], [day("2026-11-03")].into());
    assert_eq!(
        run.on[&ids[1]],
        [day("2026-11-03"), day("2026-11-04")].into()
    );
    assert_eq!(
        facts.runs.missed["sma-cross"][&ids[0]],
        [day("2026-11-04")].into()
    );
    assert!(lost.runs.runs.is_empty());
    // While `run --once` is at work the report still reads its file, and it leaves no lock behind.
    assert_eq!(locks, locks_after);
}

#[tokio::test]
async fn a_weekly_run_is_on_for_the_days_of_its_weeks() {
    // Without a bar of the next week that one counts too, and with a bar that came too late it does not.
    for (missed, last) in [(false, "2026-11-13"), (true, "2026-11-08")] {
        weekly_days_on(missed, last);
    }
}

fn weekly_days_on(missed: bool, last: &str) {
    let folder = std::env::temp_dir().join(format!("sw-month-weeks-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let account = folder.join("paper.db");
    drop(PaperBackplane::open(&account).unwrap());
    let id: InstrumentId = "TCS.NS".parse().unwrap();
    let spec = resolve_strategy_spec("sma-cross", Qty::new(dec!(1))).unwrap();
    let spec = spec.with_symbols(std::slice::from_ref(&id));
    let risk = WorkspaceConfig::default().risk;
    let began = ns(day("2026-10-30"));
    let kept = Settings::of(began, "sma-cross", None, None, &spec, "1w", risk);
    let log = RunLog::start(&dir_beside(&account), kept).unwrap();
    log.add(&Line::Bar(Seen {
        symbol: id.to_string(),
        open_ns: ns(day("2026-11-02")),
        close_ns: ns(day("2026-11-06")) + 1,
        traded: true,
        orders: Vec::new(),
    }));
    if missed {
        log.add(&Line::Bar(Seen {
            symbol: id.to_string(),
            open_ns: ns(day("2026-11-09")),
            close_ns: ns(day("2026-11-13")) + 1,
            traded: false,
            orders: Vec::new(),
        }));
    }
    // It ends now, long after. No later week counts.
    drop(log);
    let facts = read(&account).unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
    let on = &facts.runs.runs[0].on[&id];
    let (first, last) = (day("2026-11-02"), day(last));
    let want: BTreeSet<_> = first.iter_days().take_while(|d| *d <= last).collect();
    assert_eq!(*on, want);
}

#[tokio::test]
async fn a_pause_is_named_beside_the_numbers() {
    let pause = |from: &str, to: Option<&str>| Pause {
        from_ns: ns(day(from)),
        to_ns: to.map(|to| ns(day(to))),
        ended: Vec::new(),
        limit: None,
    };
    let mut paper = facts();
    paper
        .runs
        .runs
        .push(on("idle", &["AAPL"], "2025-02-01", NOW, &[]));
    let begun = vec![
        pause("2026-10-05", Some("2026-10-07")),
        pause("2026-11-10", None),
    ];
    for name in ["sma-cross", "idle"] {
        paper.pauses.insert(name.into(), begun.clone());
    }
    // It began after the month.
    paper
        .pauses
        .insert("rsi".into(), vec![pause("2026-12-02", None)]);
    let holdings = folder("paused", &real());
    let now = ns(day(NOW));
    let report = build(
        &Feed::default(),
        &holdings,
        &[(None, &Ok(paper))],
        day("2026-11-01"),
        now,
        None,
    )
    .await;
    std::fs::remove_dir_all(&holdings).unwrap();
    let report = report.unwrap();
    let idle = part(&report, "idle").empty.clone().unwrap();
    for text in [part(&report, "sma-cross").unsure.join(" "), idle] {
        assert!(
            text.contains("It was paused from 5 October 2026 to 7 October 2026"),
            "{text}"
        );
        assert!(
            text.contains("It is paused since 10 November 2026"),
            "{text}"
        );
    }
    let other = part(&report, "rsi (INR)").unsure.join(" ");
    assert!(!other.contains("paused"), "{other}");
}

#[tokio::test]
async fn a_list_of_pauses_that_cannot_be_read_is_a_note_and_no_error() {
    let mut paper = facts();
    paper.pauses_unknown = Some("cannot read paused.json".into());
    let holdings = folder("paused-unread", &real());
    let now = ns(day(NOW));
    let report = build(
        &Feed::default(),
        &holdings,
        &[(None, &Ok(paper))],
        day("2026-11-01"),
        now,
        None,
    )
    .await;
    std::fs::remove_dir_all(&holdings).unwrap();
    let report = report.unwrap();
    let text = part(&report, "sma-cross").unsure.join(" ");
    assert!(
        text.contains("not known whether it was paused: cannot read paused.json."),
        "{text}"
    );
}

/// In two accounts nobody else trades the share, so both strategies count, each with its own money.
#[tokio::test]
async fn one_share_in_two_accounts_counts_in_both() {
    let trade = |id: &str, qty| fill(id, "INFY.NS", "2025-02-03", Side::Buy, qty, dec!(200));
    let one = |name: &str, fills| PaperFacts {
        fills,
        runs: runs(vec![on(name, &["INFY.NS"], "2025-02-01", NOW, &[])]),
        ..PaperFacts::default()
    };
    let usual = Account {
        name: None,
        path: "paper.db".into(),
    };
    let trend = Account {
        name: Some("trend".into()),
        path: "accounts/trend/paper.db".into(),
    };
    let nothing = std::env::temp_dir().join("stockwise-monthly-no-holdings");
    let show = async |papers: &[Paper<'_>]| {
        let now = ns(day(NOW));
        build(
            &Feed::default(),
            &nothing,
            papers,
            day("2026-11-01"),
            now,
            None,
        )
        .await
        .unwrap()
    };
    let (own, other) = (
        Ok(one("rsi", vec![trade("rsi-1", dec!(2))])),
        Ok(one("rsi", vec![trade("rsi-1", dec!(3))])),
    );
    let report = show(&[(Some(&usual), &own), (Some(&trend), &other)]).await;
    let titles: Vec<_> = report.parts.iter().map(|p| p.title.as_str()).collect();
    assert_eq!(
        titles,
        ["Your shares", "rsi, usual account", "rsi, account trend"]
    );
    let (first, second) = (&report.parts[1].json, &report.parts[2].json);
    assert_eq!(
        (&first["account"], &second["account"]),
        (&json!("usual"), &json!("trend"))
    );
    assert_eq!(first["set_aside"], "401.00");
    assert_eq!(second["set_aside"], "601.00");
    assert_eq!(first["left_out"], json!([]));
    assert_eq!(second["left_out"], json!([]));
    let shown = text::text(&report);
    assert!(shown.contains("never added together"), "{shown}");

    // Alone, each is what it was without accounts.
    let alone = show(&[(None, &other)]).await;
    assert_eq!(alone.parts[1].title, "rsi");
    assert_eq!(alone.parts[1].json["account"], Value::Null);
    assert_eq!(alone.parts[1].json["profit"], second["profit"]);
    assert!(!text::text(&alone).contains("account trend"));

    // An account without a strategy is not worth a part, and one that cannot be read is named.
    let empty = Ok(PaperFacts::default());
    let report = show(&[(Some(&usual), &empty), (Some(&trend), &other)]).await;
    assert_eq!(report.parts.len(), 2);
    let report = show(&[(Some(&usual), &empty), (Some(&trend), &empty)]).await;
    assert!(
        report.parts[1]
            .empty
            .as_ref()
            .unwrap()
            .contains("No strategy had begun")
    );
    let broken = Err(anyhow::anyhow!("it is damaged"));
    let report = show(&[(Some(&usual), &own), (Some(&trend), &broken)]).await;
    assert_eq!(report.parts[2].title, "Paper strategies, account trend");
    assert!(report.outage);
}

/// `--daily` adds the days and changes nothing else.
#[tokio::test]
async fn the_days_end_with_the_profit_of_the_whole_time() {
    let report = made("daily", &real(), facts(), "2026-11-01").await;
    let (plain, mut daily) = (json(&report, false), json(&report, true));
    assert!(plain["paper"][0].get("days").is_none());
    for part in daily["paper"].as_array_mut().unwrap() {
        let days = part.as_object_mut().unwrap().remove("days").unwrap();
        let (first, last) = (&days[0], days.as_array().unwrap().last().unwrap());
        assert_eq!(first["day"], part["from"]);
        assert_eq!(last["day"], part["to"]);
        let number = |value: &Value| value.as_str().unwrap().parse::<Decimal>().unwrap();
        let money = number(&part["set_aside"]);
        for (value, growth, profit) in [
            ("value", "growth_pct", &part["profit"]),
            ("index_value", "index_growth_pct", &part["index"]["profit"]),
        ] {
            let profit = number(profit);
            assert!(
                (number(&last[value]) - money - profit).abs() <= dec!(0.01),
                "{last}"
            );
            let pct = (profit / money * dec!(100)).round_dp(2);
            assert!(
                (number(&last[growth]) - pct).abs() <= dec!(0.01),
                "{last} {pct}"
            );
        }
    }
    assert_eq!(daily, plain);
}
