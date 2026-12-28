use super::*;
use crate::cli::portfolio::tests::{NOW, holdings as two_shares};
use crate::cli::returns::tests::{Feed, day, folder, line, ns};
use rust_decimal_macros::dec;
use stockwise_types::Currency;

/// What an import saves beside the numbers, and an app must not get.
const PRIVATE: [&str; 4] = [
    "ORDER-1100000000000001",
    "INE000A00000",
    "MADE UP",
    "sw-returns",
];

fn trades() -> Vec<Value> {
    let mut trades = vec![
        line("TCS.NS", "2025-01-01", "buy", "10", "1000"),
        line("TCS.NS", "2025-07-01", "sell", "4", "600"),
        line("INFY.NS", "2025-02-03", "buy", "5", "1000"),
    ];
    for trade in &mut trades {
        trade["id"] = format!("{}-{}", PRIVATE[0], trade["date"]).into();
    }
    trades
}

fn clean(said: &str) {
    for private in PRIVATE {
        assert!(!said.contains(private), "{private}: {said}");
    }
    let said = said.to_lowercase();
    for broker in Broker::value_variants() {
        let name = broker.name().to_lowercase();
        assert!(!said.contains(&name), "{name}: {said}");
    }
}

#[test]
fn a_note_loses_the_name_of_every_broker_wherever_it_stands() {
    for broker in Broker::value_variants() {
        let name = broker.name();
        for (note, wanted) in [
            (format!("your {name} holdings"), "your holdings"),
            (format!("{name}'s file"), "your broker's file"),
            (format!("read from {name}."), "read from your broker."),
        ] {
            assert_eq!(without_broker(&note), wanted);
            clean(&without_broker(&note));
        }
    }
}

/// Trades of every broker at once, so that a note about any of them is in the answer.
#[tokio::test]
async fn no_answer_names_any_broker() {
    let folder = folder("ai-brokers", &trades());
    for broker in Broker::value_variants() {
        let id = broker.name().to_lowercase();
        let file = json!({ "format": 1, "broker": id, "trades": trades() });
        let path = folder.join(format!("{id}-trades.json"));
        std::fs::write(path, file.to_string()).unwrap();
    }
    let now = ns(day("2026-12-24"));
    let command = returns::report(&Feed::default(), &folder, None, now, None).await;
    let command = returns::show::json(&command.unwrap()).to_string();
    for broker in Broker::value_variants() {
        assert!(command.contains(broker.name()), "{command}");
    }
    let told = earned(&Feed::default(), &folder, None, now, None)
        .await
        .unwrap();
    clean(&told.to_string());
    clean(&json!(dated(&folder, "TCS.NS").unwrap()).to_string());
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn the_dated_trades_of_a_share_come_without_what_only_the_import_needs() {
    let folder = folder("ai-trades", &trades());
    for name in ["TCS.NS", "NSE:TCS", "tcs"] {
        let found = dated(&folder, name).unwrap();
        let days: Vec<String> = found.iter().map(|t| t.day.to_string()).collect();
        assert_eq!(days, ["2025-07-01", "2025-01-01"], "{name}");
        assert_eq!((found[0].side, found[0].quantity), ("sell", dec!(4)));
        assert_eq!((found[0].value, found[1].value), (dec!(600), dec!(1000)));
    }
    let said = json!(dated(&folder, "TCS.NS").unwrap());
    clean(&said.to_string());
    // A new field is a decision, not an accident.
    let keys: Vec<&String> = said[0].as_object().unwrap().keys().collect();
    assert_eq!(
        keys.len(),
        8,
        "the day, side, symbol, quantity, price, value, currency and charges: {keys:?}"
    );
    let none = dated(&folder, "WIPRO.NS").unwrap_err();
    assert_eq!(none.code, "not_found");
    assert!(!none.message.contains("WIPRO"), "{none}");
    std::fs::remove_dir_all(&folder).unwrap();
}

#[tokio::test]
async fn what_was_earned_is_the_answer_of_the_command() {
    let folder = folder("ai-returns", &trades());
    let (feed, now) = (Feed::default(), ns(day("2026-12-24")));
    let to = Some(day("2026-01-01"));
    let command = returns::report(&feed, &folder, to, now, None)
        .await
        .unwrap();
    let told = earned(&feed, &folder, Some("2026-01-01"), now, None)
        .await
        .unwrap();
    let mut command = returns::show::json(&command);
    // The command names the broker.
    let note = command["notes"][1].as_str().unwrap();
    assert!(note.contains("your Groww holdings are not imported"));
    command["notes"][1] = note.replace("Groww ", "").into();
    assert_eq!(told, command);
    assert_eq!(told["shares"].as_array().unwrap().len(), 2);
    assert_eq!(told["verdict"]["verdict"], "too_early");
    let said = told.to_string();
    clean(&said);
    for (to, says) in [
        ("March", "a date such as"),
        ("2027-01-01", "in the future"),
        ("2024-12-31", "before the first imported trade"),
    ] {
        let why = earned(&feed, &folder, Some(to), now, None)
            .await
            .unwrap_err();
        assert!(why.message.contains(says), "{why}");
    }
    std::fs::remove_dir_all(&folder).unwrap();
}

#[tokio::test]
async fn an_error_names_no_share_no_order_and_no_file() {
    let now = ns(day("2026-12-24"));
    let mut wrong = trades();
    wrong[0]["quantity"] = "-1".into();
    let damaged = folder("ai-damaged", &wrong);
    let down = Feed {
        down: true,
        ..Feed::default()
    };
    let error = earned(&Feed::default(), &damaged, None, now, None)
        .await
        .unwrap_err();
    // The command names the order and the folder.
    let command = returns::report(&Feed::default(), &damaged, None, now, None).await;
    assert!(format!("{:#}", command.err().unwrap()).contains(PRIVATE[0]));
    clean(&error.message);
    std::fs::write(damaged.join("groww-trades.json"), "ORDER-1100000000000001").unwrap();
    clean(&dated(&damaged, "TCS.NS").unwrap_err().message);
    std::fs::remove_dir_all(&damaged).unwrap();

    let whole = folder("ai-down", &trades());
    let error = earned(&down, &whole, None, now, None).await.unwrap_err();
    assert_eq!(error.code, "network");
    assert!(!error.message.contains("TCS"), "{error}");
    clean(&error.message);
    std::fs::remove_dir_all(&whole).unwrap();

    let empty = folder("ai-empty", &[]);
    for error in [
        dated(&empty, "TCS.NS").unwrap_err(),
        earned(&down, &empty, None, now, None).await.unwrap_err(),
    ] {
        assert_eq!(error.code, "not_found");
    }
    std::fs::remove_dir_all(&empty).unwrap();
}

#[test]
fn the_holdings_have_the_numbers_of_the_command() {
    let (positions, rows) = two_shares();
    let report = portfolio::report(&positions, &rows, Currency::USD, NOW);
    let command = portfolio::report_json(&report, Currency::USD, false, &[]);
    let line = "TCS: split, after your Groww file".to_string();
    let known = Shown {
        cfg: WorkspaceConfig::default(),
        dates: vec!["your Groww holdings are 4 days old; left out: MADE UP".into()],
        days: vec![holdings::ImportDay {
            as_of: Some(day("2026-12-20")),
            left_out: 1,
        }],
        splits: vec![line.clone(), line],
        split: vec![
            ("NSE:TCS".parse().unwrap(), true),
            ("NSE:INFY".parse().unwrap(), false),
        ],
        unknown: vec!["ITC".into()],
    };
    let told = listed(&report, &positions, &known, true);
    clean(&told.to_string());
    assert_eq!(
        told["splits"],
        json!({ "corrected": ["NSE:TCS"], "check_the_number": ["NSE:INFY"], "not_known": ["ITC"] })
    );
    let shares = told["shares"].as_array().unwrap();
    assert_eq!(shares.len(), 2);
    for (share, held) in shares.iter().zip(command["holdings"].as_array().unwrap()) {
        for key in [
            "symbol",
            "currency",
            "quantity",
            "last",
            "value",
            "pct_of_total",
            "day_change",
            "total_gain",
        ] {
            assert_eq!(share[key], held[key], "{key}");
        }
    }
    assert_eq!(shares[0]["average_cost"], json!(dec!(180)));
    for (key, of_command) in [
        ("totals", "totals"),
        ("converted", "converted"),
        ("not_in_totals", "left_out"),
    ] {
        assert_eq!(told[key], command[of_command], "{key}");
    }
    assert_eq!(told["imported_as_of"], json!(["2026-12-20"]));
    assert_eq!(told["shares_without_a_symbol"], 1);
}
