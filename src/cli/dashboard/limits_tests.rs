use super::*;
use crate::cli::dashboard::facts::tests::{NOW, config, rows};
use std::path::PathBuf;
use stockwise_engine::CostModel;
use stockwise_types::{Money, OrderIntent, OrderType, RiskLimits, TimeInForce};

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sw-limits-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The clock of these tests is the real one, because the engine dates trades by it.
fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn order(paper: &mut PaperBackplane, symbol: &str, qty: Decimal, limit: Decimal, price: Decimal) {
    let instrument: InstrumentId = symbol.parse().unwrap();
    let price = Price::try_new(price).unwrap();
    let intent = OrderIntent::Submit {
        client_order_id: format!("{symbol}-{qty}-{limit}"),
        instrument: instrument.clone(),
        side: Side::Buy,
        qty: Qty::new(qty),
        order_type: OrderType::Limit {
            price: Price::try_new(limit).unwrap(),
        },
        tif: TimeInForce::Gtc,
    };
    let limits = RiskLimits {
        max_order_notional: dec!(1000000),
        max_position_weight_pct: dec!(100),
        max_daily_loss: dec!(1000000),
        kill_switch_armed: false,
    };
    let marks = BTreeMap::from([(instrument, price)]);
    paper
        .execute_order_with_marks(
            &intent,
            price,
            Currency::USD,
            &CostModel::none(),
            &limits,
            &marks,
        )
        .unwrap();
}

/// 100,000 dollars, of which 20 NVDA were bought at 100.
pub(crate) fn bought(name: &str) -> PathBuf {
    let path = folder(name).join("paper.db");
    let mut paper = PaperBackplane::open(&path).unwrap();
    paper
        .deposit(Money::new(dec!(100000), Currency::USD))
        .unwrap();
    order(&mut paper, "NVDA", dec!(20), dec!(100), dec!(100));
    path
}

fn nvda(last: Decimal) -> Vec<Row> {
    let id: InstrumentId = "NVDA".parse().unwrap();
    vec![Row {
        id: id.to_string(),
        symbol: "NVDA".into(),
        venue: "yahoo".into(),
        last: Some(last),
        ts_ns: Some(now() * NS_PER_SEC),
        fetched_at: now(),
        ..Row::default()
    }]
}

fn settings(loss: &str, weight: &str) -> WorkspaceConfig {
    WorkspaceConfig::load_from_str(&format!(
        "[risk]\nmax_daily_loss = \"{loss}\"\nmax_position_weight_pct = \"{weight}\"\n"
    ))
    .unwrap()
}

fn shown(path: &Path, cfg: &WorkspaceConfig, rows: &[Row]) -> Paper {
    match account(path, cfg, rows, now()) {
        Account::Open(paper) => *paper,
        other => panic!("{other:?}"),
    }
}

#[test]
fn an_account_far_from_its_limits() {
    let paper = shown(&bought("calm"), &settings("5000", "25"), &nvda(dec!(110)));
    assert_eq!(paper.answer, "Yes. Nothing is close to a limit.");
    assert_eq!(paper.facts[0].lost_today, Some(dec!(0)));
    assert_eq!(paper.positions[0].name, "NVDA, 20");
    assert_eq!(paper.positions[0].value.as_deref(), Some("$2,200"));
    assert_eq!(paper.positions[0].gain.as_ref().unwrap().0, dec!(200));
    assert_eq!(paper.cash, ["$98,000"]);
    let (symbol, share) = paper.facts[0].largest.clone().unwrap();
    // 2,200 of 100,200.
    assert_eq!((symbol.as_str(), share.round_dp(2)), ("NVDA", dec!(2.20)));
}

#[test]
fn a_price_fetched_under_another_name_of_the_share_counts() {
    let mut rows = nvda(dec!(110));
    rows[0].id = "NASDAQ:NVDA".into();
    let paper = shown(&bought("names"), &settings("5000", "25"), &rows);
    assert_eq!(paper.answer, "Yes. Nothing is close to a limit.");
    assert_eq!(paper.positions[0].value.as_deref(), Some("$2,200"));
}

#[test]
fn a_loss_close_to_its_limit_says_so_and_then_that_it_is_reached() {
    let path = bought("loss");
    // 20 shares, 40 each: 800 lost today.
    let close = shown(&path, &settings("1000", "25"), &nvda(dec!(60)));
    assert_eq!(close.facts[0].lost_today, Some(dec!(800)));
    assert_eq!(
        close.answer,
        "Yes, but close. The paper loss is at 80% of its limit."
    );
    let calm = shown(&path, &settings("1001", "25"), &nvda(dec!(60)));
    assert_eq!(calm.answer, "Yes. Nothing is close to a limit.");
    let hit = shown(&path, &settings("800", "25"), &nvda(dec!(60)));
    assert_eq!(
        hit.answer,
        "No. Today\u{2019}s paper loss has reached its limit."
    );
}

#[test]
fn a_position_close_to_its_limit_is_named() {
    let path = bought("size");
    let close = shown(&path, &settings("5000", "2.4"), &nvda(dec!(100)));
    assert_eq!(
        close.answer,
        "Yes, but close. NVDA is at 83% of the limit for one position."
    );
    let over = shown(&path, &settings("5000", "1.5"), &nvda(dec!(100)));
    assert_eq!(
        over.answer,
        "No. NVDA is larger than the limit for one position."
    );
}

#[test]
fn without_a_current_price_the_answer_is_not_yes() {
    let path = bought("waiting");
    let mut old = nvda(dec!(100));
    old[0].fetched_at = now() - 10 * 3_600;
    let mut failed = old.clone();
    failed[0].stale = true;
    let mut ahead = nvda(dec!(100));
    ahead[0].fetched_at = now() + 3_600;
    for rows in [Vec::new(), old, failed, ahead] {
        let paper = shown(&path, &settings("5000", "25"), &rows);
        assert_eq!(
            paper.answer,
            "Checking. Your open position needs a current price first."
        );
        assert_eq!(paper.facts[0].lost_today, None);
        assert_eq!(paper.facts[0].largest, None);
        assert_eq!(paper.positions[0].value, None);
    }
}

#[test]
fn the_stop_switch_is_said_first() {
    let cfg = WorkspaceConfig::load_from_str("[risk]\nkill_switch_armed = true\n").unwrap();
    let paper = shown(&bought("stop"), &cfg, &nvda(dec!(100)));
    assert!(paper.answer.starts_with("The stop switch is on"));
}

#[test]
fn an_order_that_waits_is_listed_and_not_filled() {
    let path = bought("order");
    let mut paper = PaperBackplane::open(&path).unwrap();
    order(&mut paper, "NVDA", dec!(5), dec!(90), dec!(100));
    drop(paper);
    let before = std::fs::read(&path).unwrap();
    // The price is now below the limit of the waiting order.
    let paper = shown(&path, &settings("5000", "25"), &nvda(dec!(80)));
    assert_eq!(paper.waiting, ["Buy 5 NVDA"]);
    assert_eq!(paper.positions[0].name, "NVDA, 20");
    assert!(before == std::fs::read(&path).unwrap());
}

#[test]
fn an_account_that_cannot_be_read_gives_its_reason() {
    let path = folder("damaged").join("paper.db");
    assert!(matches!(
        account(&path, &config(), &rows(), NOW),
        Account::None
    ));
    std::fs::write(&path, "not a database, but long enough to look at").unwrap();
    assert!(matches!(
        account(&path, &config(), &rows(), NOW),
        Account::Unreadable(_)
    ));
    assert!(wanted(&path).is_empty());
}

/// Pretend that everything in the account at `path` was done three days ago.
fn three_days_ago(path: &Path) {
    let account = rusqlite::Connection::open(path).unwrap();
    let days = 3 * 86_400 * NS_PER_SEC;
    account
        .execute_batch(&format!(
            "UPDATE fills SET ts_ns = ts_ns - {days}, booked_ns = booked_ns - {days};
             UPDATE orders SET ts_ns = ts_ns - {days};
             DELETE FROM trading_day; DELETE FROM day_start;
             DELETE FROM clock_doubts; DELETE FROM last_prices;"
        ))
        .unwrap();
}

#[test]
fn todays_loss_counts_from_yesterdays_close_and_not_from_the_purchase() {
    let path = bought("earlier");
    three_days_ago(&path);
    // Bought at 100, closed at 110, now 105: up since the purchase, down 100 today.
    let mut rows = nvda(dec!(105));
    rows[0].prev = Some(dec!(110));
    let paper = shown(&path, &settings("5000", "25"), &rows);
    assert_eq!(paper.facts[0].lost_today, Some(dec!(100)));
    assert_eq!(paper.positions[0].gain.as_ref().unwrap().0, dec!(100));
    assert!(paper.notes.is_empty(), "{:?}", paper.notes);
}

/// 100,000 dollars with 20 NVDA bought at 100, and 100,000 rupees with 10 TCS.NS bought at 1000.
fn two_currencies(name: &str) -> PathBuf {
    let path = bought(name);
    let mut paper = PaperBackplane::open(&path).unwrap();
    paper
        .deposit(Money::new(dec!(100000), Currency::INR))
        .unwrap();
    let id: InstrumentId = "TCS.NS".parse().unwrap();
    let price = Price::try_new(dec!(1000)).unwrap();
    let intent = OrderIntent::Submit {
        client_order_id: "tcs".into(),
        instrument: id.clone(),
        side: Side::Buy,
        qty: Qty::new(dec!(10)),
        order_type: OrderType::Limit { price },
        tif: TimeInForce::Day,
    };
    let limits = RiskLimits {
        max_order_notional: dec!(1000000),
        max_position_weight_pct: dec!(100),
        max_daily_loss: dec!(1000000),
        kill_switch_armed: false,
    };
    let marks = BTreeMap::from([(id, price)]);
    paper
        .execute_order_with_marks(
            &intent,
            price,
            Currency::INR,
            &CostModel::none(),
            &limits,
            &marks,
        )
        .unwrap();
    path
}

#[test]
fn a_limit_reached_in_one_currency_is_said_whatever_the_other_does() {
    let path = two_currencies("both");
    let cfg = settings("500", "25");
    let tcs = |last| {
        let mut row = nvda(last).remove(0);
        row.id = "TCS.NS".parse::<InstrumentId>().unwrap().to_string();
        row
    };
    // Dollars: 20 x 30 lost. Rupees: calm, then without a price.
    for rows in [
        vec![nvda(dec!(70)).remove(0), tcs(dec!(1000))],
        nvda(dec!(70)),
    ] {
        let paper = shown(&path, &cfg, &rows);
        assert_eq!(
            paper.answer,
            "No. Today\u{2019}s USD paper loss has reached its limit."
        );
        assert_eq!(paper.facts.len(), 2);
    }
    // Rupees: 10 x 60 lost.
    let paper = shown(&path, &cfg, &[nvda(dec!(100)).remove(0), tcs(dec!(940))]);
    assert_eq!(
        paper.answer,
        "No. Today\u{2019}s INR paper loss has reached its limit."
    );
    let paper = shown(&path, &cfg, &nvda(dec!(100)));
    assert_eq!(
        paper.answer,
        "Checking. Your open INR position needs a current price first."
    );
}

#[test]
fn an_account_without_money_can_add_nothing() {
    let path = folder("empty").join("paper.db");
    let mut paper = PaperBackplane::open(&path).unwrap();
    paper
        .deposit(Money::new(dec!(2000), Currency::USD))
        .unwrap();
    order(&mut paper, "NVDA", dec!(20), dec!(100), dec!(100));
    drop(paper);
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch("UPDATE cash SET amount = '-2000'")
        .unwrap();
    drop(conn);
    let paper = shown(&path, &settings("100000", "100"), &nvda(dec!(100)));
    assert!(
        paper
            .answer
            .starts_with("No. The paper account has no money left in USD"),
        "{}",
        paper.answer
    );
}
